// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Vulkan compute backend.
//!
//! `ash` with runtime loading only: `vulkan-1.dll`, `libvulkan.so.1`, or
//! `libvulkan.so` on Android is opened at first use, so building needs no
//! SDK and a machine without a loader answers [`DeviceError::NoDriver`].
//!
//! # The model, and why it is this simple
//!
//! * **Memory.** Every [`DeviceBufferInner`] is its own `VkBuffer` in
//!   persistently mapped host-visible, host-coherent memory (device-local
//!   too when the device has it, which is every ARM SoC). Uploads and
//!   downloads are `memcpy`s; there are no transfer queues or staging.
//! * **Ordering.** All streams share the device's one compute queue, and
//!   every submitted command buffer opens with a full memory barrier, so
//!   submissions execute in submission order with each one's writes
//!   visible to the next. A stream wait is therefore already satisfied,
//!   and an event is just "the serial submitted so far".
//! * **Completion.** One fence per submission; a fence signalling means
//!   every earlier submission on the queue is done too. A buffer
//!   remembers the serial of the last submission that bound it, and host
//!   access waits for exactly that.
//! * **Lifetime.** A submission holds its buffers, pipeline and
//!   descriptor pool until its fence is seen signalled, so dropping a
//!   buffer can always free it immediately.
//!
//! shortcut: one queue and a dedicated allocation per buffer; upgrade to
//! per-stream queues, timeline semaphores and slab sub-allocation when a
//! workload is bound by submission concurrency or allocation count.

pub(crate) use crate::allocator::device_pool_enabled;
use crate::{
    DeviceArch, DeviceCaps, DeviceError, KernelArg, KernelArgs, LaunchConfig, Result,
    SharedMemoryCaps, VulkanCaps,
};
use ash::vk;
use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, CStr, CString};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, Weak};

fn vk_err(what: &str, r: vk::Result) -> DeviceError {
    DeviceError::Driver(format!("{what}: {r:?}"))
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

// ── Loader and instance (process lifetime) ──────────────────────────

struct Loader {
    _entry: ash::Entry,
    instance: ash::Instance,
    version: u32,
}

static LOADER: OnceLock<std::result::Result<Loader, String>> = OnceLock::new();

fn loader() -> Result<&'static Loader> {
    match LOADER.get_or_init(load) {
        Ok(l) => Ok(l),
        Err(why) => {
            tracing::debug!(target: "gpu.vulkan", "no Vulkan: {why}");
            Err(DeviceError::NoDriver)
        }
    }
}

/// The system loader, or a driver loaded directly when the loader shows
/// no device. Some Android builds ship a loader whose implicit vendor
/// layer hides the GPU from a process that is not an app (measured on a
/// Huawei P30: zero physical devices, while the Mali HAL driver loads and
/// answers itself), so the vendor ICDs are tried next.
fn load() -> std::result::Result<Loader, String> {
    // SAFETY: opens the platform Vulkan loader; ash only resolves
    // `vkGetInstanceProcAddr` from it.
    let mut why = match unsafe { ash::Entry::load() } {
        Ok(entry) => match instance_on(entry, false) {
            Ok(l) => return Ok(l),
            Err(e) => e,
        },
        Err(e) => e.to_string(),
    };
    for path in direct_drivers() {
        // SAFETY: a Vulkan driver exporting `vkGetInstanceProcAddr`.
        let Ok(entry) = (unsafe { ash::Entry::load_from(&path) }) else {
            continue;
        };
        match instance_on(entry, true) {
            Ok(l) => {
                tracing::info!(target: "gpu.vulkan", "using Vulkan driver {} directly", path.display());
                return Ok(l);
            }
            Err(e) => why = format!("{why}; {}: {e}", path.display()),
        }
    }
    Err(why)
}

/// `CRATONVM_VK_ICD`, then (Android) the vendor HAL drivers.
fn direct_drivers() -> Vec<std::path::PathBuf> {
    let mut out: Vec<_> = cratonvm_types::flags::runtime_var_os("CRATONVM_VK_ICD")
        .map(std::path::PathBuf::from)
        .into_iter()
        .collect();
    if cfg!(target_os = "android") {
        let dir = if cfg!(target_pointer_width = "64") {
            "/vendor/lib64/hw"
        } else {
            "/vendor/lib/hw"
        };
        if let Ok(rd) = std::fs::read_dir(dir) {
            let mut hal: Vec<_> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("vulkan.") && n.ends_with(".so"))
                })
                .collect();
            hal.sort();
            out.extend(hal);
        }
    }
    out
}

/// An instance on `entry` that sees at least one physical device.
fn instance_on(entry: ash::Entry, direct: bool) -> std::result::Result<Loader, String> {
    // SAFETY: a global-level query on a loaded entry.
    let version = match unsafe { entry.try_enumerate_instance_version() } {
        Ok(Some(v)) => v,
        // A driver used directly may not export the 1.1 query; the
        // device's own `apiVersion` is checked when it is probed.
        _ if direct => vk::API_VERSION_1_1,
        _ => vk::API_VERSION_1_0,
    };
    if version < vk::API_VERSION_1_1 {
        return Err("the Vulkan loader is older than 1.1".into());
    }
    let name = c"CratonVM";
    let app = vk::ApplicationInfo::default()
        .application_name(name)
        .engine_name(name)
        .api_version(version.min(vk::API_VERSION_1_3));
    let validate =
        cratonvm_types::flags::runtime_var("CRATONVM_VK_VALIDATE").is_ok_and(|v| v == "1");
    let layers: Vec<*const c_char> = if validate {
        vec![c"VK_LAYER_KHRONOS_validation".as_ptr()]
    } else {
        Vec::new()
    };
    let info = vk::InstanceCreateInfo::default()
        .application_info(&app)
        .enabled_layer_names(&layers);
    // SAFETY: `info` and everything it points to outlive the call.
    let instance = unsafe { entry.create_instance(&info, None) }
        .map_err(|e| format!("vkCreateInstance: {e:?}"))?;
    // SAFETY: a query on the instance just created.
    let devices = unsafe { instance.enumerate_physical_devices() }.map_or(0, |d| d.len());
    if devices == 0 {
        // SAFETY: nothing was created from this instance.
        unsafe { instance.destroy_instance(None) };
        return Err("no physical device".into());
    }
    Ok(Loader {
        _entry: entry,
        instance,
        version,
    })
}

fn split_version(v: u32) -> (u32, u32, u32) {
    (
        vk::api_version_major(v),
        vk::api_version_minor(v),
        vk::api_version_patch(v),
    )
}

// ── Device discovery ────────────────────────────────────────────────

/// Preference order of a device type; `None` refuses it. A CPU
/// implementation (`lavapipe`, SwiftShader) is slower than the JVM's own
/// JIT, so it is only taken when `CRATONVM_VK_ALLOW_CPU=1` asks for it,
/// which is what CI without a GPU does.
fn device_rank(ty: vk::PhysicalDeviceType, allow_cpu: bool) -> Option<u8> {
    match ty {
        vk::PhysicalDeviceType::DISCRETE_GPU => Some(0),
        vk::PhysicalDeviceType::INTEGRATED_GPU => Some(1),
        vk::PhysicalDeviceType::VIRTUAL_GPU => Some(2),
        vk::PhysicalDeviceType::CPU if allow_cpu => Some(4),
        vk::PhysicalDeviceType::CPU => None,
        _ => Some(3),
    }
}

fn type_name(ty: vk::PhysicalDeviceType) -> &'static str {
    match ty {
        vk::PhysicalDeviceType::DISCRETE_GPU => "discrete",
        vk::PhysicalDeviceType::INTEGRATED_GPU => "integrated",
        vk::PhysicalDeviceType::VIRTUAL_GPU => "virtual",
        vk::PhysicalDeviceType::CPU => "cpu",
        _ => "other",
    }
}

const FLOAT_CONTROLS_EXT: &CStr = c"VK_KHR_shader_float_controls";

struct Probed {
    pd: vk::PhysicalDevice,
    caps: DeviceCaps,
    queue_family: u32,
    features: vk::PhysicalDeviceFeatures,
    float_controls_ext: bool,
    limits: vk::PhysicalDeviceLimits,
}

fn probe_all(l: &Loader) -> Result<Vec<Probed>> {
    let inst = &l.instance;
    let allow_cpu =
        cratonvm_types::flags::runtime_var("CRATONVM_VK_ALLOW_CPU").is_ok_and(|v| v == "1");
    // SAFETY: instance-level queries on a live instance.
    let pds = unsafe { inst.enumerate_physical_devices() }
        .map_err(|e| vk_err("vkEnumeratePhysicalDevices", e))?;
    let mut found = Vec::new();
    for pd in pds {
        // SAFETY: `pd` came from this instance.
        let props = unsafe { inst.get_physical_device_properties(pd) };
        if props.api_version < vk::API_VERSION_1_1 {
            continue;
        }
        let Some(rank) = device_rank(props.device_type, allow_cpu) else {
            continue;
        };
        // SAFETY: as above.
        let families = unsafe { inst.get_physical_device_queue_family_properties(pd) };
        let Some(queue_family) = families
            .iter()
            .position(|f| f.queue_flags.contains(vk::QueueFlags::COMPUTE))
        else {
            continue;
        };
        // SAFETY: as above.
        let exts = unsafe { inst.enumerate_device_extension_properties(pd) }.unwrap_or_default();
        let float_controls_ext = exts
            .iter()
            .any(|e| e.extension_name_as_c_str() == Ok(FLOAT_CONTROLS_EXT));
        let mut sg = vk::PhysicalDeviceSubgroupProperties::default();
        let mut fc = vk::PhysicalDeviceFloatControlsProperties::default();
        {
            let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut sg);
            if props.api_version >= vk::API_VERSION_1_2 || float_controls_ext {
                p2 = p2.push_next(&mut fc);
            }
            // SAFETY: every chained struct is a core-1.1 query or one the
            // device advertises.
            unsafe { inst.get_physical_device_properties2(pd, &mut p2) };
        }
        // SAFETY: as above.
        let features = unsafe { inst.get_physical_device_features(pd) };
        // SAFETY: as above.
        let mem = unsafe { inst.get_physical_device_memory_properties(pd) };
        let on = |b: vk::Bool32| b == vk::TRUE;
        let vulkan = VulkanCaps {
            api_version: split_version(props.api_version),
            driver_version: props.driver_version,
            vendor_id: props.vendor_id,
            device_type: type_name(props.device_type),
            subgroup_size: sg.subgroup_size,
            float64: on(features.shader_float64),
            int64: on(features.shader_int64),
            float_controls_f32: on(fc.shader_denorm_preserve_float32)
                && on(fc.shader_signed_zero_inf_nan_preserve_float32),
            float_controls_f64: on(fc.shader_denorm_preserve_float64)
                && on(fc.shader_signed_zero_inf_nan_preserve_float64),
            max_push_constants_size: props.limits.max_push_constants_size,
            max_workgroup_size_x: props.limits.max_compute_work_group_size[0],
            max_workgroup_invocations: props.limits.max_compute_work_group_invocations,
        };
        let total_global_mem = mem.memory_heaps[..mem.memory_heap_count as usize]
            .iter()
            .filter(|h| h.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL))
            .map(|h| h.size)
            .sum();
        let caps = DeviceCaps {
            ordinal: 0,
            name: props
                .device_name_as_c_str()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            compute_major: 0,
            compute_minor: 0,
            total_global_mem,
            arch: DeviceArch::Vulkan(vulkan),
            shared_memory: SharedMemoryCaps {
                integrated: matches!(
                    props.device_type,
                    vk::PhysicalDeviceType::INTEGRATED_GPU | vk::PhysicalDeviceType::CPU
                ),
                ..SharedMemoryCaps::default()
            },
        };
        found.push((
            rank,
            Probed {
                pd,
                caps,
                queue_family: queue_family as u32,
                features,
                float_controls_ext,
                limits: props.limits,
            },
        ));
    }
    found.sort_by_key(|(rank, _)| *rank);
    Ok(found
        .into_iter()
        .enumerate()
        .map(|(i, (_, mut p))| {
            p.caps.ordinal = i as u32;
            p
        })
        .collect())
}

pub(crate) fn probe_device(device_ordinal: u32) -> Result<DeviceCaps> {
    probe_all(loader()?)?
        .into_iter()
        .find(|p| p.caps.ordinal == device_ordinal)
        .map(|p| p.caps)
        .ok_or(DeviceError::NoDriver)
}

pub(crate) fn toolchain_version() -> Result<crate::ToolchainVersion> {
    let (major, minor, patch) = split_version(loader()?.version);
    Ok(crate::ToolchainVersion::Vulkan {
        major,
        minor,
        patch,
    })
}

// ── Device ──────────────────────────────────────────────────────────

/// The `VkDevice`, destroyed when the last object made from it is gone.
pub(crate) struct DeviceCore {
    device: ash::Device,
}

impl Drop for DeviceCore {
    fn drop(&mut self) {
        // SAFETY: last reference; every child object holds an `Arc` to this.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
        }
    }
}

/// A fence that outlives any thread still waiting on it.
struct Fence {
    core: Arc<DeviceCore>,
    fence: vk::Fence,
}

impl Drop for Fence {
    fn drop(&mut self) {
        // SAFETY: no waiter holds this `Fence` any more and its submission
        // has retired or the device is idle.
        unsafe { self.core.device.destroy_fence(self.fence, None) };
    }
}

type Keep = Arc<dyn std::any::Any + Send + Sync>;

struct Pending {
    serial: u64,
    fence: Arc<Fence>,
    cmd: vk::CommandBuffer,
    _keep: Vec<Keep>,
}

struct QueueState {
    queue: vk::Queue,
    pool: vk::CommandPool,
    submitted: u64,
    pending: VecDeque<Pending>,
}

type HostFn = Box<dyn FnOnce() + Send>;

pub(crate) struct VulkanDevice {
    core: Arc<DeviceCore>,
    mem: vk::PhysicalDeviceMemoryProperties,
    limits: vk::PhysicalDeviceLimits,
    shared_memory: SharedMemoryCaps,
    q: Mutex<QueueState>,
    completed: AtomicU64,
    host_funcs: Mutex<Option<mpsc::Sender<(u64, HostFn)>>>,
}

impl Drop for VulkanDevice {
    fn drop(&mut self) {
        let q = self.q.get_mut().unwrap_or_else(|p| p.into_inner());
        // SAFETY: idle device; these objects were created from it.
        unsafe {
            let _ = self.core.device.device_wait_idle();
            for p in q.pending.drain(..) {
                self.core.device.free_command_buffers(q.pool, &[p.cmd]);
            }
            self.core.device.destroy_command_pool(q.pool, None);
        }
    }
}

impl VulkanDevice {
    fn create(p: &Probed) -> Result<Arc<Self>> {
        let l = loader()?;
        let prio = [1.0f32];
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(p.queue_family)
            .queue_priorities(&prio)];
        let features = vk::PhysicalDeviceFeatures {
            robust_buffer_access: p.features.robust_buffer_access,
            shader_float64: p.features.shader_float64,
            shader_int64: p.features.shader_int64,
            ..Default::default()
        };
        let exts: Vec<*const c_char> = if p.float_controls_ext {
            vec![FLOAT_CONTROLS_EXT.as_ptr()]
        } else {
            Vec::new()
        };
        let info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_features(&features)
            .enabled_extension_names(&exts);
        // SAFETY: `p.pd` belongs to the loader's instance; `info` outlives the call.
        let device = unsafe { l.instance.create_device(p.pd, &info, None) }
            .map_err(|e| vk_err("vkCreateDevice", e))?;
        let core = Arc::new(DeviceCore { device });
        let d = &core.device;
        // SAFETY: queue 0 of a family requested above.
        let queue = unsafe { d.get_device_queue(p.queue_family, 0) };
        let pool_info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::TRANSIENT)
            .queue_family_index(p.queue_family);
        // SAFETY: live device.
        let pool = unsafe { d.create_command_pool(&pool_info, None) }
            .map_err(|e| vk_err("vkCreateCommandPool", e))?;
        // SAFETY: instance-level query.
        let mem = unsafe { l.instance.get_physical_device_memory_properties(p.pd) };
        Ok(Arc::new(Self {
            core,
            mem,
            limits: p.limits,
            shared_memory: p.caps.shared_memory,
            q: Mutex::new(QueueState {
                queue,
                pool,
                submitted: 0,
                pending: VecDeque::new(),
            }),
            completed: AtomicU64::new(0),
            host_funcs: Mutex::new(None),
        }))
    }

    fn submitted(&self) -> u64 {
        lock(&self.q).submitted
    }

    /// Drop every submission whose fence has signalled, oldest first.
    fn retire(&self, q: &mut QueueState) {
        while let Some(front) = q.pending.front() {
            // SAFETY: the fence is live (held by `front`).
            match unsafe { self.core.device.get_fence_status(front.fence.fence) } {
                Ok(true) => {}
                _ => break,
            }
            let p = q.pending.pop_front().expect("front exists");
            // SAFETY: the command buffer's execution has completed.
            unsafe { self.core.device.free_command_buffers(q.pool, &[p.cmd]) };
            self.completed.store(p.serial, Ordering::Release);
        }
    }

    fn is_done(&self, serial: u64) -> bool {
        if serial == 0 || self.completed.load(Ordering::Acquire) >= serial {
            return true;
        }
        self.retire(&mut lock(&self.q));
        self.completed.load(Ordering::Acquire) >= serial
    }

    /// Block until submission `serial` (and so everything before it) is done.
    fn wait_serial(&self, serial: u64) -> Result<()> {
        if self.is_done(serial) {
            return Ok(());
        }
        let fence = lock(&self.q)
            .pending
            .iter()
            .find(|p| p.serial >= serial)
            .map(|p| Arc::clone(&p.fence));
        if let Some(f) = fence {
            // SAFETY: `f` keeps the fence alive across the wait.
            unsafe { self.core.device.wait_for_fences(&[f.fence], true, u64::MAX) }
                .map_err(|e| vk_err("vkWaitForFences", e))?;
        }
        self.retire(&mut lock(&self.q));
        Ok(())
    }

    /// Record one command buffer and submit it after everything before it.
    fn submit(
        &self,
        keep: Vec<Keep>,
        record: impl FnOnce(&ash::Device, vk::CommandBuffer),
    ) -> Result<u64> {
        let d = &self.core.device;
        let mut q = lock(&self.q);
        self.retire(&mut q);
        let alloc = vk::CommandBufferAllocateInfo::default()
            .command_pool(q.pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: the pool is externally synchronised by `q`.
        let cmd = unsafe { d.allocate_command_buffers(&alloc) }
            .map_err(|e| vk_err("vkAllocateCommandBuffers", e))?[0];
        // SAFETY: `cmd` is a fresh primary command buffer from `q.pool`;
        // the queue is externally synchronised by `q`.
        let fence = unsafe {
            (|| {
                let begin = vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
                d.begin_command_buffer(cmd, &begin)
                    .map_err(|e| vk_err("vkBeginCommandBuffer", e))?;
                // After every earlier submission, on any stream.
                let before = vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                    .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE);
                d.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::PipelineStageFlags::ALL_COMMANDS,
                    vk::DependencyFlags::empty(),
                    &[before],
                    &[],
                    &[],
                );
                record(d, cmd);
                // Kernel writes visible to the host once the fence signals.
                let after = vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                    .dst_access_mask(vk::AccessFlags::HOST_READ);
                d.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::PipelineStageFlags::HOST,
                    vk::DependencyFlags::empty(),
                    &[after],
                    &[],
                    &[],
                );
                d.end_command_buffer(cmd)
                    .map_err(|e| vk_err("vkEndCommandBuffer", e))?;
                let fence = d
                    .create_fence(&vk::FenceCreateInfo::default(), None)
                    .map_err(|e| vk_err("vkCreateFence", e))?;
                let fence = Arc::new(Fence {
                    core: Arc::clone(&self.core),
                    fence,
                });
                let cmds = [cmd];
                let submit = vk::SubmitInfo::default().command_buffers(&cmds);
                d.queue_submit(q.queue, &[submit], fence.fence)
                    .map_err(|e| vk_err("vkQueueSubmit", e))?;
                Ok(fence)
            })()
        };
        let fence = match fence {
            Ok(f) => f,
            Err(e) => {
                // SAFETY: never submitted.
                unsafe { d.free_command_buffers(q.pool, &[cmd]) };
                return Err(e);
            }
        };
        q.submitted += 1;
        let serial = q.submitted;
        for k in &keep {
            if let Some(a) = k.downcast_ref::<VkAlloc>() {
                a.last_use.store(serial, Ordering::Release);
            }
        }
        q.pending.push_back(Pending {
            serial,
            fence,
            cmd,
            _keep: keep,
        });
        Ok(serial)
    }

    /// Run host functions on one thread, each after its serial completes.
    fn host_func_sender(self: &Arc<Self>) -> Result<mpsc::Sender<(u64, HostFn)>> {
        let mut slot = lock(&self.host_funcs);
        if let Some(tx) = slot.as_ref() {
            return Ok(tx.clone());
        }
        let (tx, rx) = mpsc::channel::<(u64, HostFn)>();
        let weak = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("cratonvm-vk-hostfn".into())
            .spawn(move || {
                for (serial, f) in rx {
                    if let Some(d) = weak.upgrade() {
                        let _ = d.wait_serial(serial);
                    }
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
                }
            })
            .map_err(|e| DeviceError::Driver(format!("spawning the host-callback thread: {e}")))?;
        *slot = Some(tx.clone());
        Ok(tx)
    }
}

/// Memory type `bits` allows that has all of `want`, or `None`.
fn pick_memory_type(
    mem: &vk::PhysicalDeviceMemoryProperties,
    bits: u32,
    want: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..mem.memory_type_count).find(|&i| {
        bits & (1 << i) != 0 && mem.memory_types[i as usize].property_flags.contains(want)
    })
}

/// Host-visible coherent memory, best first: device-local and cached
/// (ARM SoCs), host-cached (fast readback on a discrete GPU), then any.
fn memory_preferences() -> [vk::MemoryPropertyFlags; 4] {
    use vk::MemoryPropertyFlags as F;
    let hv = F::HOST_VISIBLE | F::HOST_COHERENT;
    [
        hv | F::DEVICE_LOCAL | F::HOST_CACHED,
        hv | F::HOST_CACHED,
        hv | F::DEVICE_LOCAL,
        hv,
    ]
}

// ── Streams and events ──────────────────────────────────────────────

pub(crate) struct VulkanStream {
    device: Arc<VulkanDevice>,
}

/// An event is the serial submitted when it was recorded; 0 is "nothing
/// to wait for".
pub(crate) struct VkEvent {
    serial: AtomicU64,
    device: Mutex<Weak<VulkanDevice>>,
}

thread_local! {
    static CURRENT_DEVICE: std::cell::RefCell<Weak<VulkanDevice>> =
        const { std::cell::RefCell::new(Weak::new()) };
}

impl crate::backend_api::RawEventDestroy<*mut VkEvent> for VulkanDevice {
    fn is_null(ev: &*mut VkEvent) -> bool {
        ev.is_null()
    }
    fn bind_for_destroy(&self) {}
    unsafe fn destroy_event(&self, ev: *mut VkEvent) {
        // SAFETY: forwarded; the caller owns `ev` uniquely.
        unsafe { <VulkanBackend as crate::backend_api::DriverApi>::event_destroy(ev) }
    }
}

pub(crate) type EventPool = crate::backend_api::RawEventPool<*mut VkEvent, VulkanDevice>;

// ── Context ─────────────────────────────────────────────────────────

#[derive(Clone)]
pub(crate) struct DeviceContextInner {
    device: Arc<VulkanDevice>,
    default_stream: Arc<VulkanStream>,
    event_pool: Arc<EventPool>,
}

impl DeviceContextInner {
    pub(crate) fn new(device_ordinal: u32) -> Result<Self> {
        Self::new_for_vm(device_ordinal, 0)
    }

    pub(crate) fn new_for_vm(device_ordinal: u32, _vm_identity: u64) -> Result<Self> {
        let probed = probe_all(loader()?)?
            .into_iter()
            .find(|p| p.caps.ordinal == device_ordinal)
            .ok_or(DeviceError::NoDriver)?;
        let device = VulkanDevice::create(&probed)?;
        Ok(Self {
            default_stream: Arc::new(VulkanStream {
                device: Arc::clone(&device),
            }),
            event_pool: Arc::new(EventPool::new(Arc::clone(&device))),
            device,
        })
    }

    pub(crate) fn record_alloc_event(&self, event: &crate::Event) -> Result<()> {
        let raw = Arc::as_ptr(&self.default_stream);
        event.set_recorded_on(raw);
        // SAFETY: `event` is live and `raw` points at a live stream.
        unsafe {
            <VulkanBackend as crate::backend_api::DriverApi>::event_record(
                event.cu_event_raw(),
                raw,
            )
        }
    }

    pub(crate) fn synchronize(&self) -> Result<()> {
        self.device.wait_serial(self.device.submitted())
    }

    pub(crate) fn bind_to_thread(&self) -> Result<()> {
        CURRENT_DEVICE.with(|c| *c.borrow_mut() = Arc::downgrade(&self.device));
        Ok(())
    }

    pub(crate) fn device(&self) -> &Arc<VulkanDevice> {
        &self.device
    }

    pub(crate) fn event_pool(&self) -> &Arc<EventPool> {
        &self.event_pool
    }
}

// ── Module ──────────────────────────────────────────────────────────

struct PipelineEntry {
    core: Arc<DeviceCore>,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

impl Drop for PipelineEntry {
    fn drop(&mut self) {
        // SAFETY: no pending submission holds this entry any more.
        unsafe {
            let d = &self.core.device;
            d.destroy_pipeline(self.pipeline, None);
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

/// A per-launch descriptor pool, freed with its submission.
struct DescriptorPool {
    core: Arc<DeviceCore>,
    pool: vk::DescriptorPool,
}

impl Drop for DescriptorPool {
    fn drop(&mut self) {
        // SAFETY: the submission using the set has retired.
        unsafe { self.core.device.destroy_descriptor_pool(self.pool, None) };
    }
}

/// `(kernel, block x, buffer count, push-constant bytes)`.
type PipelineKey = (String, u32, u32, u32);

pub(crate) struct DeviceModuleInner {
    device: Arc<VulkanDevice>,
    shader: vk::ShaderModule,
    kernels: Vec<String>,
    pipelines: Mutex<HashMap<PipelineKey, Arc<PipelineEntry>>>,
}

impl Drop for DeviceModuleInner {
    fn drop(&mut self) {
        // SAFETY: pipelines already created keep their own copy of the
        // code; the module itself is unused after creation.
        unsafe {
            self.device
                .core
                .device
                .destroy_shader_module(self.shader, None)
        };
    }
}

/// The `OpEntryPoint` names in a SPIR-V binary.
fn entry_points(words: &[u32]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 5;
    while i < words.len() {
        let (len, opcode) = ((words[i] >> 16) as usize, words[i] & 0xffff);
        if len == 0 || i + len > words.len() {
            break;
        }
        if opcode == 15 && len > 3 {
            let bytes: Vec<u8> = words[i + 3..i + len]
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .take_while(|&b| b != 0)
                .collect();
            out.push(String::from_utf8_lossy(&bytes).into_owned());
        }
        i += len;
    }
    out
}

/// Append a scalar to a push-constant block at its natural alignment —
/// the layout `jit-vulkan` declares.
fn push_scalar(block: &mut Vec<u8>, bytes: &[u8]) {
    while block.len() % bytes.len() != 0 {
        block.push(0);
    }
    block.extend_from_slice(bytes);
}

impl DeviceModuleInner {
    fn from_spirv(
        ctx: &DeviceContextInner,
        words: &[u32],
        module_name: &str,
        kernel_names: &[&'static str],
    ) -> Result<Self> {
        if words.first() != Some(&0x0723_0203) {
            return Err(DeviceError::Load(format!(
                "{module_name}: not a SPIR-V module"
            )));
        }
        let names = entry_points(words);
        if let Some(missing) = kernel_names.iter().find(|k| !names.iter().any(|n| n == *k)) {
            return Err(DeviceError::KernelNotFound((*missing).to_string()));
        }
        let info = vk::ShaderModuleCreateInfo::default().code(words);
        // SAFETY: `words` is a complete SPIR-V binary that outlives the call.
        let shader =
            unsafe { ctx.device.core.device.create_shader_module(&info, None) }.map_err(|e| {
                DeviceError::Load(format!("{module_name}: vkCreateShaderModule: {e:?}"))
            })?;
        Ok(Self {
            device: Arc::clone(&ctx.device),
            shader,
            kernels: kernel_names.iter().map(|s| s.to_string()).collect(),
            pipelines: Mutex::new(HashMap::new()),
        })
    }

    fn pipeline(&self, key: &PipelineKey) -> Result<Arc<PipelineEntry>> {
        let mut cache = lock(&self.pipelines);
        if let Some(p) = cache.get(key) {
            return Ok(Arc::clone(p));
        }
        let (kernel, block_x, n_buffers, push_len) = key;
        let d = &self.device.core.device;
        let bindings: Vec<_> = (0..*n_buffers)
            .map(|i| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(i)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
            .collect();
        let core = Arc::clone(&self.device.core);
        // SAFETY: plain object creation on a live device; every create-info
        // and the slices it points to outlive their call. Partially built
        // objects are released by `PipelineEntry::drop` on the error path.
        unsafe {
            let set_layout = d
                .create_descriptor_set_layout(
                    &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                    None,
                )
                .map_err(|e| vk_err("vkCreateDescriptorSetLayout", e))?;
            let mut entry = PipelineEntry {
                core,
                set_layout,
                layout: vk::PipelineLayout::null(),
                pipeline: vk::Pipeline::null(),
            };
            let ranges = [vk::PushConstantRange {
                stage_flags: vk::ShaderStageFlags::COMPUTE,
                offset: 0,
                size: *push_len,
            }];
            let set_layouts = [set_layout];
            let layout_info = vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&set_layouts)
                .push_constant_ranges(if *push_len > 0 { &ranges } else { &[] });
            entry.layout = d
                .create_pipeline_layout(&layout_info, None)
                .map_err(|e| vk_err("vkCreatePipelineLayout", e))?;
            let name = CString::new(kernel.as_str())
                .map_err(|_| DeviceError::KernelNotFound(kernel.clone()))?;
            let map = [vk::SpecializationMapEntry {
                constant_id: 0,
                offset: 0,
                size: 4,
            }];
            let data = block_x.to_le_bytes();
            let spec = vk::SpecializationInfo::default()
                .map_entries(&map)
                .data(&data);
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(self.shader)
                .name(&name)
                .specialization_info(&spec);
            let info = vk::ComputePipelineCreateInfo::default()
                .flags(vk::PipelineCreateFlags::DISPATCH_BASE)
                .stage(stage)
                .layout(entry.layout);
            entry.pipeline = d
                .create_compute_pipelines(vk::PipelineCache::null(), &[info], None)
                .map_err(|(_, e)| {
                    DeviceError::Load(format!("{kernel}: vkCreateComputePipelines: {e:?}"))
                })?[0];
            let entry = Arc::new(entry);
            cache.insert(key.clone(), Arc::clone(&entry));
            Ok(entry)
        }
    }

    pub(crate) fn optimal_block_size(
        &self,
        _ctx: &DeviceContextInner,
        _kernel: &str,
    ) -> Option<u32> {
        let l = &self.device.limits;
        Some(
            crate::DEFAULT_ELEMENTWISE_BLOCK
                .min(l.max_compute_work_group_size[0])
                .min(l.max_compute_work_group_invocations),
        )
    }

    pub(crate) fn launch_raw_on_stream(
        &self,
        _ctx: &DeviceContextInner,
        _stream: &Arc<VulkanStream>,
        kernel: &str,
        cfg: &LaunchConfig,
        args: KernelArgs,
    ) -> Result<()> {
        if !self.kernels.iter().any(|k| k == kernel) {
            return Err(DeviceError::KernelNotFound(kernel.to_string()));
        }
        let l = &self.device.limits;
        let (bx, by, bz) = cfg.block;
        if by != 1
            || bz != 1
            || bx == 0
            || bx > l.max_compute_work_group_size[0]
            || bx > l.max_compute_work_group_invocations
        {
            return Err(DeviceError::Launch(format!(
                "block {:?} is not a 1-D workgroup this device accepts",
                cfg.block
            )));
        }
        let (gx, gy, gz) = cfg.grid;
        if gy > l.max_compute_work_group_count[1] || gz > l.max_compute_work_group_count[2] {
            return Err(DeviceError::Launch(format!(
                "grid {:?} exceeds the device",
                cfg.grid
            )));
        }

        let mut push = Vec::new();
        let mut buffers = Vec::new();
        let mut keep: Vec<Keep> = Vec::new();
        for a in &args.raw {
            match a {
                KernelArg::DevicePtr { _keep_alive, .. } => {
                    let alloc = _keep_alive.downcast_ref::<VkAlloc>().ok_or_else(|| {
                        DeviceError::Launch("a device pointer from another backend".into())
                    })?;
                    buffers.push(alloc.buffer);
                    keep.push(Arc::clone(_keep_alive));
                }
                KernelArg::I32(v) => push_scalar(&mut push, &v.to_le_bytes()),
                KernelArg::F32(v) => push_scalar(&mut push, &v.to_le_bytes()),
                KernelArg::I64(v) => push_scalar(&mut push, &v.to_le_bytes()),
                KernelArg::F64(v) => push_scalar(&mut push, &v.to_le_bytes()),
            }
        }
        if push.len() as u32 > l.max_push_constants_size {
            return Err(DeviceError::Launch(format!(
                "{} bytes of scalar arguments exceed maxPushConstantsSize",
                push.len()
            )));
        }
        let entry = self.pipeline(&(
            kernel.to_string(),
            bx,
            buffers.len() as u32,
            push.len() as u32,
        ))?;
        keep.push(Arc::clone(&entry) as Keep);

        let d = &self.device.core.device;
        let mut set = None;
        if !buffers.is_empty() {
            let sizes = [vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_BUFFER,
                descriptor_count: buffers.len() as u32,
            }];
            let pool_info = vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&sizes);
            // SAFETY: live device; `pool_info` outlives the call.
            let pool = unsafe { d.create_descriptor_pool(&pool_info, None) }
                .map_err(|e| vk_err("vkCreateDescriptorPool", e))?;
            let pool = Arc::new(DescriptorPool {
                core: Arc::clone(&self.device.core),
                pool,
            });
            let layouts = [entry.set_layout];
            let alloc = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(pool.pool)
                .set_layouts(&layouts);
            // SAFETY: the pool holds exactly one set of this layout.
            let s = unsafe { d.allocate_descriptor_sets(&alloc) }
                .map_err(|e| vk_err("vkAllocateDescriptorSets", e))?[0];
            let infos: Vec<_> = buffers
                .iter()
                .map(|&buffer| vk::DescriptorBufferInfo {
                    buffer,
                    offset: 0,
                    range: vk::WHOLE_SIZE,
                })
                .collect();
            let writes: Vec<_> = infos
                .iter()
                .enumerate()
                .map(|(i, info)| {
                    vk::WriteDescriptorSet::default()
                        .dst_set(s)
                        .dst_binding(i as u32)
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .buffer_info(std::slice::from_ref(info))
                })
                .collect();
            // SAFETY: every buffer is kept alive by `keep` until retirement.
            unsafe { d.update_descriptor_sets(&writes, &[]) };
            keep.push(pool as Keep);
            set = Some(s);
        }

        let max_x = l.max_compute_work_group_count[0].max(1);
        self.device.submit(keep, |d, cmd| {
            // SAFETY: recording into a command buffer in the recording state
            // with objects `keep` holds alive.
            unsafe {
                d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, entry.pipeline);
                if let Some(s) = set {
                    d.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::COMPUTE,
                        entry.layout,
                        0,
                        &[s],
                        &[],
                    );
                }
                if !push.is_empty() {
                    d.cmd_push_constants(
                        cmd,
                        entry.layout,
                        vk::ShaderStageFlags::COMPUTE,
                        0,
                        &push,
                    );
                }
                // Grids wider than the device's limit run as several
                // dispatches; the base keeps `WorkgroupId` global.
                let mut base = 0;
                while base < gx {
                    let n = (gx - base).min(max_x);
                    d.cmd_dispatch_base(cmd, base, 0, 0, n, gy, gz);
                    base += n;
                }
            }
        })?;
        Ok(())
    }
}

// ── Buffers ─────────────────────────────────────────────────────────

/// One `VkBuffer` with its own persistently mapped memory.
pub(crate) struct VkAlloc {
    core: Arc<DeviceCore>,
    device: Weak<VulkanDevice>,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    bytes: usize,
    /// Serial of the last submission that bound this buffer.
    last_use: AtomicU64,
}

// SAFETY: `ptr` is a mapping of memory this allocation owns; host access
// through it is ordered by `wait_idle`, and the handles are thread-safe.
unsafe impl Send for VkAlloc {}
// SAFETY: as above.
unsafe impl Sync for VkAlloc {}

impl Drop for VkAlloc {
    fn drop(&mut self) {
        // SAFETY: no pending submission holds this allocation, so the
        // device no longer uses it; freeing the memory unmaps it.
        unsafe {
            self.core.device.destroy_buffer(self.buffer, None);
            self.core.device.free_memory(self.memory, None);
        }
    }
}

impl VkAlloc {
    fn new(dev: &Arc<VulkanDevice>, bytes: usize) -> Result<Self> {
        let d = &dev.core.device;
        let size = bytes.max(4).div_ceil(4) * 4;
        let info = vk::BufferCreateInfo::default()
            .size(size as u64)
            .usage(
                vk::BufferUsageFlags::STORAGE_BUFFER
                    | vk::BufferUsageFlags::TRANSFER_SRC
                    | vk::BufferUsageFlags::TRANSFER_DST,
            )
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: live device; every handle created here is released on the
        // error paths below or by `Drop`.
        unsafe {
            let buffer = d
                .create_buffer(&info, None)
                .map_err(|e| vk_err("vkCreateBuffer", e))?;
            let req = d.get_buffer_memory_requirements(buffer);
            let mut memory = None;
            for want in memory_preferences() {
                let Some(ty) = pick_memory_type(&dev.mem, req.memory_type_bits, want) else {
                    continue;
                };
                let ai = vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(ty);
                if let Ok(m) = d.allocate_memory(&ai, None) {
                    memory = Some(m);
                    break;
                }
            }
            let Some(memory) = memory else {
                d.destroy_buffer(buffer, None);
                return Err(DeviceError::Driver(format!(
                    "no host-visible memory for a {size}-byte buffer"
                )));
            };
            let mapped = d
                .bind_buffer_memory(buffer, memory, 0)
                .and_then(|_| d.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()));
            match mapped {
                Ok(ptr) => Ok(Self {
                    core: Arc::clone(&dev.core),
                    device: Arc::downgrade(dev),
                    buffer,
                    memory,
                    ptr: ptr.cast(),
                    bytes: size,
                    last_use: AtomicU64::new(0),
                }),
                Err(e) => {
                    d.destroy_buffer(buffer, None);
                    d.free_memory(memory, None);
                    Err(vk_err("vkMapMemory", e))
                }
            }
        }
    }

    /// Wait until no submitted kernel can still touch this buffer.
    fn wait_idle(&self) -> Result<()> {
        match self.device.upgrade() {
            Some(d) => d.wait_serial(self.last_use.load(Ordering::Acquire)),
            // The device waited idle when it went away.
            None => Ok(()),
        }
    }
}

/// No-op: a submission holds its buffers until its fence is seen, so the
/// allocator never needs the event to know when a buffer is free.
pub(crate) fn note_keep_alive_fence(
    _keep_alive: &BufferKeepAlive,
    _stream_id: Option<u64>,
    _event: Option<Arc<crate::Event>>,
) {
}

pub(crate) type BufferKeepAlive = Arc<dyn std::any::Any + Send + Sync + 'static>;

pub(crate) struct DeviceBufferInner<T> {
    alloc: Arc<VkAlloc>,
    len: usize,
    _marker: std::marker::PhantomData<T>,
}

impl<T> DeviceBufferInner<T> {
    fn bytes(len: usize) -> Result<usize> {
        len.checked_mul(std::mem::size_of::<T>())
            .ok_or_else(|| DeviceError::Memcpy("device alloc size overflows".into()))
    }

    fn alloc(ctx: &DeviceContextInner, len: usize) -> Result<Self> {
        Ok(Self {
            alloc: Arc::new(VkAlloc::new(&ctx.device, Self::bytes(len)?)?),
            len,
            _marker: std::marker::PhantomData,
        })
    }

    pub(crate) fn uninit(ctx: &DeviceContextInner, len: usize) -> Result<Self> {
        Self::alloc(ctx, len)
    }

    pub(crate) fn zeros(ctx: &DeviceContextInner, len: usize) -> Result<Self> {
        let buf = Self::alloc(ctx, len)?;
        // SAFETY: a fresh mapping of `bytes` bytes no kernel has seen.
        unsafe { std::ptr::write_bytes(buf.alloc.ptr, 0, buf.alloc.bytes) };
        Ok(buf)
    }

    pub(crate) fn from_host(ctx: &DeviceContextInner, host: &[T]) -> Result<Self> {
        let buf = Self::alloc(ctx, host.len())?;
        buf.copy_from_host(host)?;
        Ok(buf)
    }

    /// Zero-copy import of a host range is not implemented
    /// (`VK_EXT_external_memory_host`); the caller falls back to a copy.
    ///
    /// # Safety
    /// Nothing is retained, so there is nothing to uphold.
    pub(crate) unsafe fn from_shared_host_unchecked(
        _ctx: &DeviceContextInner,
        _host: &[T],
        _mapped_dev_ptr: Option<u64>,
        _keep_alive: Option<BufferKeepAlive>,
    ) -> Result<Self> {
        Err(DeviceError::Driver(
            "zero-copy host import is not implemented on the Vulkan backend".into(),
        ))
    }

    /// Host-visible memory zeroed synchronously: no allocation event needed.
    pub(crate) fn new_shared_zeroed(ctx: &DeviceContextInner, len: usize) -> Result<(Self, bool)> {
        Ok((Self::zeros(ctx, len)?, false))
    }

    pub(crate) fn is_shared_host_mapped(&self) -> bool {
        false
    }

    /// Uploads synchronously, then records `last_write_event`.
    ///
    /// # Safety
    /// `last_write_event` is null or a live event; `upload_stream` is live.
    pub(crate) unsafe fn from_host_async_unchecked(
        ctx: &DeviceContextInner,
        host: &[T],
        upload_stream: *const VulkanStream,
        last_write_event: *mut VkEvent,
    ) -> Result<Self> {
        let buf = Self::from_host(ctx, host)?;
        if !last_write_event.is_null() {
            // SAFETY: caller guarantees both handles are live.
            unsafe {
                <VulkanBackend as crate::backend_api::DriverApi>::event_record(
                    last_write_event,
                    upload_stream,
                )?
            };
        }
        Ok(buf)
    }

    pub(crate) fn copy_from_host(&self, host: &[T]) -> Result<()> {
        if host.len() != self.len {
            return Err(DeviceError::Memcpy(format!(
                "copy_from_host length mismatch: host.len()={}, buffer.len()={}",
                host.len(),
                self.len
            )));
        }
        self.alloc.wait_idle()?;
        // SAFETY: the mapping holds at least `len` elements and no kernel
        // uses the buffer (waited above).
        unsafe {
            std::ptr::copy_nonoverlapping(
                host.as_ptr().cast::<u8>(),
                self.alloc.ptr,
                std::mem::size_of_val(host),
            )
        };
        Ok(())
    }

    fn read_range(&self, dst: &mut [T], offset: usize) -> Result<()> {
        let end = offset
            .checked_add(dst.len())
            .ok_or_else(|| DeviceError::Memcpy("offset + len overflows".into()))?;
        if end > self.len {
            return Err(DeviceError::Memcpy(format!(
                "download out of bounds: offset={offset} len={} buffer={}",
                dst.len(),
                self.len
            )));
        }
        self.alloc.wait_idle()?;
        // SAFETY: bounds checked above; every kernel writing the buffer has
        // completed and its writes were made host-visible by the barrier
        // ending its command buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.alloc.ptr.add(Self::bytes(offset)?),
                dst.as_mut_ptr().cast::<u8>(),
                std::mem::size_of_val(dst),
            )
        };
        Ok(())
    }

    pub(crate) fn to_host(&self, dst: &mut [T], _wait_event: Option<*mut VkEvent>) -> Result<()> {
        if dst.len() != self.len {
            return Err(DeviceError::Memcpy(format!(
                "to_host length mismatch: dst.len()={}, buffer.len()={}",
                dst.len(),
                self.len
            )));
        }
        self.read_range(dst, 0)
    }

    pub(crate) fn to_host_async_raw(
        &self,
        dst: &mut [T],
        _user_stream: *const VulkanStream,
        _wait_event: Option<*mut VkEvent>,
    ) -> Result<()> {
        self.read_range(dst, 0)
    }

    pub(crate) fn to_host_async_range_raw(
        &self,
        dst: &mut [T],
        offset: usize,
        _user_stream: *const VulkanStream,
        _wait_event: Option<*mut VkEvent>,
    ) -> Result<()> {
        self.read_range(dst, offset)
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn bind_to_thread(&self) -> Result<()> {
        Ok(())
    }

    pub(crate) fn set_retire_with_fence(
        &self,
        _stream_id: Option<u64>,
        _event: Option<Arc<crate::Event>>,
    ) {
    }

    pub(crate) fn add_retire_fence(
        &self,
        _stream_id: Option<u64>,
        _event: Option<Arc<crate::Event>>,
    ) {
    }
}

impl<T: Send + Sync + 'static> DeviceBufferInner<T> {
    pub(crate) fn device_ptr_arg(&self) -> (u64, BufferKeepAlive) {
        (
            Arc::as_ptr(&self.alloc) as u64,
            Arc::clone(&self.alloc) as BufferKeepAlive,
        )
    }
}

/// Downloads are synchronous `memcpy`s, so staging needs no pinning.
pub(crate) struct PinnedHostInner<T: Copy> {
    buf: Vec<T>,
}

impl<T: Copy + Default> PinnedHostInner<T> {
    pub(crate) fn new(_ctx: &crate::DeviceContext, len: usize) -> Result<Self> {
        Ok(Self {
            buf: vec![T::default(); len],
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.buf.len()
    }

    /// # Safety
    /// See [`crate::PinnedHostBuffer::as_mut_slice`].
    pub(crate) unsafe fn as_mut_slice(&self) -> &mut [T] {
        // SAFETY: the caller guarantees exclusive access.
        unsafe { std::slice::from_raw_parts_mut(self.buf.as_ptr() as *mut T, self.buf.len()) }
    }
}

// ── Backend contract ────────────────────────────────────────────────

pub(crate) struct VulkanBackend;
pub(crate) type Backend = VulkanBackend;

impl crate::backend_api::BackendApi for VulkanBackend {
    type Context = DeviceContextInner;
    type Module = DeviceModuleInner;
    type Stream = Arc<VulkanStream>;

    fn probe_device(device_ordinal: u32) -> Result<DeviceCaps> {
        probe_device(device_ordinal)
    }

    fn backend_kind() -> crate::BackendKind {
        crate::BackendKind::Vulkan
    }

    fn toolchain_version() -> Result<crate::ToolchainVersion> {
        toolchain_version()
    }
}

impl crate::backend_api::DeviceContextApi for DeviceContextInner {
    fn new(device_ordinal: u32) -> Result<Self> {
        Self::new(device_ordinal)
    }

    fn synchronize(&self) -> Result<()> {
        self.synchronize()
    }

    fn bind_to_thread(&self) -> Result<()> {
        self.bind_to_thread()
    }

    fn record_alloc_event(&self, event: &crate::Event) -> Result<()> {
        self.record_alloc_event(event)
    }

    fn shared_memory_caps(&self) -> SharedMemoryCaps {
        self.device.shared_memory
    }
}

impl crate::backend_api::DeviceModuleApi for DeviceModuleInner {
    type Ctx = DeviceContextInner;
    type Stream = Arc<VulkanStream>;

    fn from_kernel_image(
        ctx: &Self::Ctx,
        image: &crate::KernelImage<'_>,
        module_name: &str,
        kernel_names: &[&'static str],
    ) -> Result<Self> {
        match image {
            crate::KernelImage::SpirV(words) => {
                Self::from_spirv(ctx, words, module_name, kernel_names)
            }
            other => Err(DeviceError::UnsupportedImage(match other {
                crate::KernelImage::Ptx(_) => "PTX handed to the Vulkan backend; it loads SPIR-V",
                crate::KernelImage::OpenClSource(_) => {
                    "OpenCL source handed to the Vulkan backend; it loads SPIR-V"
                }
                _ => "HIP kernel handed to the Vulkan backend; it loads SPIR-V",
            })),
        }
    }

    fn optimal_block_size(&self, ctx: &Self::Ctx, kernel: &str) -> Option<u32> {
        self.optimal_block_size(ctx, kernel)
    }

    fn launch_raw_on_stream(
        &self,
        ctx: &Self::Ctx,
        stream: &Self::Stream,
        kernel: &str,
        cfg: &LaunchConfig,
        args: KernelArgs,
    ) -> Result<()> {
        self.launch_raw_on_stream(ctx, stream, kernel, cfg, args)
    }
}

/// The device behind a raw stream.
///
/// # Safety
/// `stream` must point at a live [`VulkanStream`].
unsafe fn stream_device(stream: *const VulkanStream) -> Arc<VulkanDevice> {
    // SAFETY: caller contract.
    Arc::clone(unsafe { &(*stream).device })
}

impl crate::backend_api::DriverApi for VulkanBackend {
    type DeviceHandle = Arc<VulkanDevice>;
    type StreamHandle = Arc<VulkanStream>;
    type RawStream = *const VulkanStream;
    type RawEvent = *mut VkEvent;

    fn device_bind(device: &Self::DeviceHandle) -> Result<()> {
        CURRENT_DEVICE.with(|c| *c.borrow_mut() = Arc::downgrade(device));
        Ok(())
    }

    /// Every stream shares the one queue, which already orders the new
    /// stream after all earlier work.
    fn fork_default_stream(device: &Self::DeviceHandle) -> Result<Self::StreamHandle> {
        Ok(Arc::new(VulkanStream {
            device: Arc::clone(device),
        }))
    }

    fn stream_raw(stream: &Self::StreamHandle) -> Self::RawStream {
        Arc::as_ptr(stream)
    }

    fn stream_token(stream: Self::RawStream) -> usize {
        stream as usize
    }

    fn event_create() -> Result<Self::RawEvent> {
        let device = CURRENT_DEVICE.with(|c| c.borrow().clone());
        Ok(Box::into_raw(Box::new(VkEvent {
            serial: AtomicU64::new(0),
            device: Mutex::new(device),
        })))
    }

    unsafe fn event_record(event: Self::RawEvent, stream: Self::RawStream) -> Result<()> {
        // SAFETY: caller guarantees both handles are live.
        let (ev, dev) = unsafe { (&*event, stream_device(stream)) };
        ev.serial.store(dev.submitted(), Ordering::Release);
        *lock(&ev.device) = Arc::downgrade(&dev);
        Ok(())
    }

    unsafe fn event_query(event: Self::RawEvent) -> Result<bool> {
        // SAFETY: caller guarantees `event` is live.
        let ev = unsafe { &*event };
        let serial = ev.serial.load(Ordering::Acquire);
        Ok(match lock(&ev.device).upgrade() {
            Some(d) => d.is_done(serial),
            None => true,
        })
    }

    unsafe fn event_synchronize(event: Self::RawEvent) -> Result<()> {
        // SAFETY: caller guarantees `event` is live.
        let ev = unsafe { &*event };
        let serial = ev.serial.load(Ordering::Acquire);
        let dev = lock(&ev.device).upgrade();
        match dev {
            Some(d) => d.wait_serial(serial),
            None => Ok(()),
        }
    }

    unsafe fn event_destroy(event: Self::RawEvent) {
        if !event.is_null() {
            // SAFETY: created by `Box::into_raw` in `event_create`, owned here.
            drop(unsafe { Box::from_raw(event) });
        }
    }

    /// Already satisfied: one queue, and a full barrier opens every
    /// submission.
    unsafe fn stream_wait_event(_stream: Self::RawStream, _event: Self::RawEvent) -> Result<()> {
        Ok(())
    }

    unsafe fn stream_synchronize(stream: Self::RawStream) -> Result<()> {
        // SAFETY: caller guarantees `stream` is live.
        let dev = unsafe { stream_device(stream) };
        dev.wait_serial(dev.submitted())
    }

    unsafe fn launch_host_func(stream: Self::RawStream, f: Box<dyn FnOnce() + Send>) -> Result<()> {
        // SAFETY: caller guarantees `stream` is live.
        let dev = unsafe { stream_device(stream) };
        let serial = dev.submitted();
        dev.host_func_sender()?
            .send((serial, f))
            .map_err(|_| DeviceError::Driver("the host-callback thread has exited".into()))
    }
}

#[cfg(test)]
mod tests;
