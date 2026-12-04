# The Vulkan Backend

**Vulkan compute backend.** GPU offload on any Vulkan 1.1 device: ARM Mali and
Adreno phones and SBCs, Raspberry Pi (`v3dv`), desktop GPUs, and Mesa's
`lavapipe` for CI without a GPU.

```text
cargo build --release -p cratonvm-cli --features gpu-driver-vulkan
cratonvm --gpu-info
cratonvm --gpu [--gpu-approx-math] -cp app.jar Main
```

---

## 1. Design

### Zero build-time dependencies

- **No SDK, `glslc` or `shaderc`.** `jit-vulkan` writes binary SPIR-V 1.3
  words in pure Rust.
- **Runtime loading.** `cuda-bridge`'s `backend_vulkan` uses `ash` with only
  the `loaded` feature: `vulkan-1.dll`, `libvulkan.so.1`, or `libvulkan.so`
  (Android) is opened at first use. No loader means `DeviceError::NoDriver`
  and the method runs on the CPU.
- **Android vendor drivers.** When the system loader shows no physical device
  (some vendor loaders hide the GPU from processes that are not apps), the
  backend loads the vendor HAL driver (`/vendor/lib64/hw/vulkan.*.so`) and
  calls it directly. `CRATONVM_VK_ICD=<path>` names a driver explicitly.
- **Mutually exclusive.** Feature `vulkan` on `cuda-bridge` (`gpu-driver-vulkan`
  on `cratonvm-cli`) cannot be combined with `cuda`, `cuda-oxide`, `hip` or
  `opencl`.

### Components

```mermaid
flowchart TD
    VM["cratonvm-vm (OffloadCache)"] --> JIT["cratonvm-jit-vulkan"]
    VM --> BRIDGE["cratonvm-cuda-bridge (backend_vulkan)"]
    JIT -->|"SPIR-V words (KernelImage::SpirV)"| BRIDGE
    BRIDGE -->|"ash, loaded at run time"| VK["Vulkan loader or vendor driver"]
```

---

## 2. Lowering (`jit-vulkan`)

`render_module(&PtxModule, &VulkanTarget)` renders the same kernel instruction
list the PTX, HIP and OpenCL targets consume.

| Concern | SPIR-V shape |
| --- | --- |
| Pointer parameters (`p<N>_ptr`, `ret_ptr`, `failure_flag`) | Storage buffers, `set = 0`, `binding` = position among the pointer parameters, viewed as `uint data[]`, decorated `Aliased`. A `%rd` register is a byte offset into the one buffer it derives from; an address whose buffer cannot be decided statically is refused. |
| Scalar parameters | One push-constant block, in parameter order, each member at the next offset aligned to its own size (4 or 8). The bridge packs `KernelArgs` by the same rule. |
| Control flow | Each basic block is one case of a `switch` inside a loop steered by a state variable, so any goto-shaped body is structured SPIR-V. |
| Workgroup size | Specialization constant 0, set by the bridge per launch. |
| `byte`/`short`/`char` stores | Two atomics (`and`, then `or`) touching only the lane's bits, so neighbouring lanes in one 32-bit word never lose each other's stores. |
| `long` reductions | Two 32-bit atomic adds with carry into the high word: exact once the kernel completes. The warp-shuffle fold is dropped (integer addition does not depend on it), so nothing depends on the subgroup size. |
| `%` | `a - (a / d) * d` from the exact division (`OpSRem` returned `MIN_VALUE % -6 == MIN_VALUE` on an NVIDIA driver). |

### Exactness

Java requires IEEE round-to-nearest for every float operation and denormal,
NaN, Inf and signed-zero behaviour. The renderer refuses, so the method stays
exact on the CPU, when:

- a kernel uses `/`, `sqrt` or `fma` on floats: Vulkan does not round them
  correctly (`/` is 2.5 ULP; `fma` may be unfused);
- a float kernel targets a device without `shaderDenormPreserveFloat32/64`
  and `shaderSignedZeroInfNanPreserveFloat32/64` (`VK_KHR_shader_float_controls`);
- a kernel uses `double` without `shaderFloat64`, or `long` without
  `shaderInt64`;
- the scalar arguments exceed `maxPushConstantsSize`;
- an instruction has no structured form (`Instr::Raw`), or a float reduction
  needs a float atomic.

`--gpu-approx-math` admits the inexact operations and devices without float
controls. `+`, `-`, `*` are correctly rounded in Vulkan and carry
`NoContraction`, so they are never fused.

Coverage over the `jit-cuda` fixture kernels for a device with fp64, int64 and
float controls is recorded in `jit-vulkan/tests/golden/vulkan/manifest.txt`
(126 of 139 render; the rest are `/`, `sqrt` or `fma`).

---

## 3. Execution and memory model (`backend_vulkan`)

- **Device choice.** Discrete, then integrated, then virtual GPUs. CPU
  implementations are refused unless `CRATONVM_VK_ALLOW_CPU=1`.
  `CRATONVM_VK_VALIDATE=1` enables `VK_LAYER_KHRONOS_validation`.
- **Memory.** Every buffer is its own `VkBuffer` in persistently mapped
  host-visible, host-coherent memory, device-local and cached when the device
  offers it (ARM SoCs), host-cached otherwise. Uploads and downloads are
  `memcpy`s. `robustBufferAccess` is enabled.
- **Ordering.** All streams share one compute queue and every submission opens
  with a full memory barrier, so submissions execute in order and see earlier
  writes. Stream waits are therefore already satisfied; an event is the serial
  submitted when it was recorded.
- **Completion.** One fence per submission. A buffer records the serial of the
  last submission that bound it; host access waits for exactly that serial. A
  submission holds its buffers, pipeline and descriptor pool until its fence is
  seen, so dropping a buffer frees it at once.
- **Launch.** Grids wider than `maxComputeWorkGroupCount[0]` run as several
  `vkCmdDispatchBase` calls, which keep `WorkgroupId` global. Kernels are 1-D.
- **Not provided.** Zero-copy aliasing of Java arrays
  (`VK_EXT_external_memory_host`), graph capture, and the built-in GEMM kernels
  (their callers run on the CPU).

---

## 4. Verification

| Check | Command | Result |
| --- | --- | --- |
| Lowering unit tests and fixture coverage | `cargo test -p cratonvm-jit-vulkan` | Pass; 126 of 139 kernels render |
| SPIR-V validity of every rendered module (strict and phone-like targets) | same, with `spirv-val` on `PATH` or in `SPIRV_VAL` | Pass (`--target-env vulkan1.1`) |
| Bridge on hardware: binding, push constants, sub-word stores, 64-bit atomic carry | `cargo test -p cratonvm-cuda-bridge --features vulkan --test vulkan_module_it` | Pass on NVIDIA RTX 2060 (Vulkan 1.4) and Mesa `lavapipe` (`CRATONVM_VK_ALLOW_CPU=1`); pass on ARM Mali-G76 (Huawei P30, Android 10, Vulkan 1.1) with the `long` kernel skipped (no `shaderInt64`) |
| End-to-end Java (`int`/`long`/`byte`/`short` maps, `long` reduction, `/` and `%`, `float` saxpy) | `cratonvm --gpu --print-gpu-decisions -cp … VulkanProbe` | RTX 2060: all kernels offload and match HotSpot 25; saxpy offloads only with `--gpu-approx-math` (the driver reports no float controls). Mali-G76 (Android build, `--real-jdk` and `--compatible`): `int`, `byte`, `short` and `/`/`%` kernels offload, `long` kernels run on the CPU, saxpy offloads with `--gpu-approx-math`; every checksum matches HotSpot 25 |

### Device notes

| Device | fp64 | int64 | Float controls | Subgroup | Consequence |
| --- | --- | --- | --- | --- | --- |
| NVIDIA RTX 2060 (Windows) | yes | yes | no | 32 | Float kernels need `--gpu-approx-math` |
| Mesa `lavapipe` | yes | yes | no | 8 | CI oracle only (`CRATONVM_VK_ALLOW_CPU=1`) |
| ARM Mali-G76 (Huawei P30, Android 10) | no | no | no | 8 | `int`/`byte`/`short` kernels offload; `long`/`double` kernels run on the CPU; float kernels need `--gpu-approx-math` |

## 5. Android

`cratonvm` runs on Android as a native (bionic) executable, which is what
reaches the vendor Vulkan driver; a musl or glibc build cannot load it. Build
from Linux with the NDK (API 29):

- C dependencies: point `openssl-sys` at an NDK-built static OpenSSL
  (`OPENSSL_DIR`, `OPENSSL_STATIC=1`), and supply a static NDK-built `libffi`
  plus `libclang_rt.builtins-aarch64-android.a` (for `__clear_cache`) through a
  `links = "ffi"` build-script override.
- The stock `aarch64-linux-android` standard library keeps each
  `thread_local!` in its own pthread key, and the VM has more of them than
  bionic's limit (`fatal runtime error: out of TLS keys`). Build the standard
  library from source (`-Zbuild-std=std,panic_unwind -Zjson-target-spec`) for a
  copy of the target spec with `"has-thread-local": true`, saved as
  `aarch64-linux-android.json` so crates keyed on the triple keep their
  dependencies.
- Run with `--java-home` pointing at any JDK 25 image (only its class files are
  read).
