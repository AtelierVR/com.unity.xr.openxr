//! Stateful Vulkan blit engine: resolves the entry points once, owns the
//! command pool, and runs exactly one copy per frame.
//!
//! The engine is the only place that actually calls into Vulkan. Every decision
//! it acts on comes from [`crate::vk_blit`]'s pure helpers, so the risky part
//! (drivers, queues, lifetimes) is as small as possible.

use std::ffi::c_void;
use std::sync::Mutex;

use crate::unity_vulkan::UnityVulkanInstance;
use crate::vk_blit::{
    self, BlitPlan, StereoLayout, VkFns, VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
    VK_ACCESS_TRANSFER_WRITE_BIT, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, VK_IMAGE_LAYOUT_UNDEFINED,
    VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_SUCCESS,
};

/// `VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL`, the layout OpenXR expects for a
/// swapchain image at `xrEndFrame` time.
pub const VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL: i32 = 3;

// --- Minimal Vulkan structs we have to build -------------------------------

#[repr(C)]
#[derive(Default)]
struct ImageSubresourceRange {
    aspect_mask: u32, // VK_IMAGE_ASPECT_COLOR_BIT = 1
    base_mip_level: u32,
    level_count: u32,
    base_array_layer: u32,
    layer_count: u32,
}

#[repr(C)]
#[derive(Default)]
struct ImageMemoryBarrier {
    ty: i32, // VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER = 45
    next: *const c_void,
    src_access_mask: u32,
    dst_access_mask: u32,
    old_layout: i32,
    new_layout: i32,
    src_queue_family_index: u32,
    dst_queue_family_index: u32,
    image: *mut c_void,
    subresource_range: ImageSubresourceRange,
}

#[repr(C)]
#[derive(Default)]
struct Offset3D {
    x: i32,
    y: i32,
    z: i32,
}

#[repr(C)]
#[derive(Default)]
struct ImageBlit {
    // VkImageSubresourceLayers = aspectMask, mipLevel, baseArrayLayer, layerCount (4x u32).
    src_subresource: [u32; 4],
    src_offsets: [Offset3D; 2],
    dst_subresource: [u32; 4],
    dst_offsets: [Offset3D; 2],
}

/// `VkExtent3D`.
#[repr(C)]
#[derive(Default)]
struct ImageExtent3D {
    width: u32,
    height: u32,
    depth: u32,
}

/// `VkImageCopy`, used when source and destination have the same extent and
/// format so no scaling or conversion is needed.
#[repr(C)]
#[derive(Default)]
struct ImageCopy {
    src_subresource: [u32; 4],
    src_offset: Offset3D,
    dst_subresource: [u32; 4],
    dst_offset: Offset3D,
    extent: ImageExtent3D,
}

fn image_copy_region(rects: crate::vk_blit::BlitRect, src_slice: u32) -> ImageCopy {
    ImageCopy {
        src_subresource: [1, 0, src_slice, 1],
        src_offset: Offset3D::default(),
        dst_subresource: [1, 0, 0, 1],
        dst_offset: Offset3D {
            x: rects.dst_offset.0,
            y: rects.dst_offset.1,
            z: 0,
        },
        extent: ImageExtent3D {
            width: rects.dst_extent.0.max(0) as u32,
            height: rects.dst_extent.1.max(0) as u32,
            depth: 1,
        },
    }
}

/// `VK_IMAGE_ASPECT_COLOR_BIT`, mip level 0, array layer 0, 1 layer.
fn full_layer() -> [u32; 4] {
    [1, 0, 0, 1]
}

/// Side of the square block read back from the swapchain for diagnostics.
const PROBE: u32 = 32;
const PROBE_BYTES: usize = (PROBE * PROBE * 4) as usize;

/// Whether the diagnostic readback probes run in the frame path.
///
/// They cost two `vkCmdCopyImageToBuffer`, four extra image barriers and a
/// `vkMapMemory`/`vkUnmapMemory` pair **per frame**, which is pure overhead once
/// the display path is known to work. Opt in with
/// `UNITY_OPENXR_SHIM_PROBE=1` when the headset shows black and we need to
/// prove whether Unity rendered or the copy lost the image.
fn probe_enabled() -> bool {
    use std::sync::OnceLock;
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("UNITY_OPENXR_SHIM_PROBE").is_some())
}

#[repr(C)]
struct BufferCreateInfo {
    ty: i32,
    next: *const c_void,
    flags: u32,
    size: u64,
    usage: u32,
    sharing_mode: u32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
}

#[repr(C)]
struct MemoryRequirements {
    size: u64,
    alignment: u64,
    memory_type_bits: u32,
}

#[repr(C)]
struct MemoryAllocateInfo {
    ty: i32,
    next: *const c_void,
    allocation_size: u64,
    memory_type_index: u32,
}

#[repr(C)]
struct BufferImageCopy {
    buffer_offset: u64,
    buffer_row_length: u32,
    buffer_image_height: u32,
    image_subresource: [u32; 4],
    image_offset: Offset3D,
    image_extent: ImageExtent3D,
}

/// Create a tiny host-visible buffer used only to read pixels back.
fn create_probe(
    fns: &VkFns,
    device: *mut c_void,
    physical: *mut c_void,
) -> (*mut c_void, *mut c_void) {
    create_probe_blocks(fns, device, physical, 1)
}

/// Same as [`create_probe`], with room for `blocks` consecutive `PROBE` blocks.
///
/// A copy with a `bufferOffset` past the allocation makes the whole submission
/// fail with `VK_ERROR_DEVICE_LOST` (the device is gone and Unity then shuts
/// down), so every probe that writes at an offset needs its own block.
fn create_probe_blocks(
    fns: &VkFns,
    device: *mut c_void,
    physical: *mut c_void,
    blocks: u64,
) -> (*mut c_void, *mut c_void) {
    create_probe_bytes(fns, device, physical, PROBE_BYTES as u64 * blocks)
}

/// Host-visible buffer of `size` bytes, for the diagnostics.
fn create_probe_bytes(
    fns: &VkFns,
    device: *mut c_void,
    physical: *mut c_void,
    size: u64,
) -> (*mut c_void, *mut c_void) {
    let (Some(create), Some(req_fn), Some(alloc), Some(bind), Some(props_fn)) = (
        fns.CreateBuffer,
        fns.GetBufferMemoryRequirements,
        fns.AllocateMemory,
        fns.BindBufferMemory,
        fns.GetPhysicalDeviceMemoryProperties,
    ) else {
        return (std::ptr::null_mut(), std::ptr::null_mut());
    };
    let info = BufferCreateInfo {
        ty: 12, // VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO
        next: std::ptr::null(),
        flags: 0,
        size,
        usage: 2, // VK_BUFFER_USAGE_TRANSFER_DST_BIT
        sharing_mode: 0,
        queue_family_index_count: 0,
        p_queue_family_indices: std::ptr::null(),
    };
    let mut buffer: *mut c_void = std::ptr::null_mut();
    // SAFETY: standard buffer creation.
    if unsafe {
        create(
            device,
            &info as *const _ as *const c_void,
            std::ptr::null(),
            &mut buffer,
        )
    } != VK_SUCCESS
    {
        return (std::ptr::null_mut(), std::ptr::null_mut());
    }
    let mut req = MemoryRequirements {
        size: 0,
        alignment: 0,
        memory_type_bits: 0,
    };
    // SAFETY: `req` is an out-parameter.
    unsafe { req_fn(device, buffer, &mut req as *mut _ as *mut c_void) };

    // VkPhysicalDeviceMemoryProperties: u32 count, then count * (u32 flags, u32 heap).
    let mut props = [0u32; 160];
    // SAFETY: the struct is at most 520 bytes, the array is 640.
    unsafe { props_fn(physical, props.as_mut_ptr() as *mut c_void) };
    let count = props[0].min(32) as usize;
    let mut type_index = u32::MAX;
    for i in 0..count {
        let flags = props[1 + i * 2];
        // HOST_VISIBLE (0x2) | HOST_COHERENT (0x4)
        if flags & 0x6 == 0x6 && (req.memory_type_bits >> i) & 1 == 1 {
            type_index = i as u32;
            break;
        }
    }
    if type_index == u32::MAX {
        return (std::ptr::null_mut(), std::ptr::null_mut());
    }
    let ainfo = MemoryAllocateInfo {
        ty: 5, // VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO
        next: std::ptr::null(),
        allocation_size: req.size,
        memory_type_index: type_index,
    };
    let mut memory: *mut c_void = std::ptr::null_mut();
    // SAFETY: standard allocation.
    if unsafe {
        alloc(
            device,
            &ainfo as *const _ as *const c_void,
            std::ptr::null(),
            &mut memory,
        )
    } != VK_SUCCESS
    {
        return (std::ptr::null_mut(), std::ptr::null_mut());
    }
    // SAFETY: `memory` was just allocated for `buffer`.
    if unsafe { bind(device, buffer, memory, 0) } != VK_SUCCESS {
        return (std::ptr::null_mut(), std::ptr::null_mut());
    }
    (buffer, memory)
}

#[repr(C)]
struct CommandPoolCreateInfo {
    ty: i32,
    next: *const c_void,
    flags: u32,
    queue_family_index: u32,
}

#[repr(C)]
struct CommandBufferAllocateInfo {
    ty: i32,
    next: *const c_void,
    command_pool: *mut c_void,
    level: i32,
    command_buffer_count: u32,
}

#[repr(C)]
struct CommandBufferBeginInfo {
    ty: i32,
    next: *const c_void,
    flags: u32,
    inheritance_info: *const c_void,
}

#[repr(C)]
struct SubmitInfo {
    ty: i32,
    next: *const c_void,
    wait_semaphore_count: u32,
    wait_semaphores: *const c_void,
    wait_dst_stage_mask: *const u32,
    command_buffer_count: u32,
    command_buffers: *const *mut c_void,
    signal_semaphore_count: u32,
    signal_semaphores: *const c_void,
}

#[repr(C)]
struct FenceCreateInfo {
    ty: i32,
    next: *const c_void,
    flags: u32,
}

/// `VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT`
const COMMAND_POOL_RESET: u32 = 1 << 1;

/// The live blit engine.
struct Engine {
    fns: VkFns,
    device: *mut c_void,
    queue: *mut c_void,
    pool: *mut c_void,
    cmd: *mut c_void,
    /// Signalled when our blit submission completes. Waiting on this instead of
    /// `vkQueueWaitIdle` matters: the queue is shared with SteamVR's
    /// compositor, and `vkQueueWaitIdle` blocks until *everything* on it —
    /// including the compositor's own submissions — finishes, which stalls the
    /// frame loop down to well under one frame per second.
    fence: *mut c_void,
    /// Frames actually copied, for diagnostics.
    pub blits: u64,
    /// Last frame skipped, with the reason, for diagnostics.
    #[allow(dead_code)]
    pub last_skip: Option<&'static str>,
    /// Host-visible buffer + memory used to read a block of the submitted
    /// swapchain image back, so the log can prove what we actually send.
    probe_buffer: *mut c_void,
    probe_memory: *mut c_void,
    /// Same, for Unity's eye texture: distinguishes "Unity renders black"
    /// from "our copy is broken".
    probe_src_buffer: *mut c_void,
    probe_src_memory: *mut c_void,
    /// Physical device, needed to allocate the band buffer lazily.
    physical: *mut c_void,
}

// SAFETY: Vulkan handles are process-wide and only touched from the graphics
// thread; the Mutex around the engine serialises access.
unsafe impl Send for Engine {}

static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);
static INIT_FAILED: Mutex<Option<String>> = Mutex::new(None);

/// Why the blit engine is unavailable, if it is.
pub fn unavailable_reason() -> Option<String> {
    INIT_FAILED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Number of real GPU copies performed this session.
pub fn blit_count() -> u64 {
    ENGINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|e| e.blits)
        .unwrap_or(0)
}

/// Initialise the engine from Unity's Vulkan objects.
///
/// Resolves only the functions we call, all through Unity's own
/// `vkGetInstanceProcAddr`, so we always talk to Unity's instance.
///
/// # Safety
/// `vk` must be the live instance Unity handed over in `UnityPluginLoad`.
/// `PFN_vkGetDeviceProcAddr`.
pub type GetDeviceProcAddr = unsafe extern "C" fn(*mut c_void, *const i8) -> *mut c_void;

/// Resolve one Vulkan entry point, typed.
///
/// Device commands **must** be resolved through `vkGetInstanceProcAddr` on the
/// instance, never through `vkGetDeviceProcAddr`.
///
/// `vkGetDeviceProcAddr` may hand back the *ICD's* own entry point (that is
/// what the loader returns for driver-known names when layers are skipped).
/// ICD entry points expect the ICD's `VkDevice`, while Unity hands us the
/// **loader's** `VkDevice`. Calling the ICD function with the loader handle
/// makes RADV reinterpret the loader object as a `radv_device` and fault on the
/// first field it reads (SIGSEGV at `address=0x8`, inside
/// `libvulkan_radeon.so`, `vkCreateCommandPool`). The loader's trampoline —
/// which is what `vkGetInstanceProcAddr` returns — performs the handle
/// translation, so it is the only safe path.
///
/// # Safety
/// `get` must be Unity's live `vkGetInstanceProcAddr`.
unsafe fn load_fn<T: Copy>(
    dget: Option<GetDeviceProcAddr>,
    device: *mut c_void,
    get: crate::vk_blit::GetInstanceProcAddr,
    instance: *mut c_void,
    name: &[u8],
) -> Option<T> {
    // Loader trampoline first: it translates the loader handle to the ICD one.
    let mut p = crate::vk_blit::resolve(get, instance, name);
    if p.is_null() {
        // Last resort only. Kept for loaders that expose device commands
        // exclusively through `vkGetDeviceProcAddr`.
        if let Some(f) = dget {
            // SAFETY: `name` is NUL-terminated and `device` is Unity's live device.
            p = unsafe { f(device, name.as_ptr() as *const i8) };
        }
    }
    if p.is_null() {
        return None;
    }
    // SAFETY: `p` is the entry point for `T`.
    Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
}

unsafe fn init(vk: &UnityVulkanInstance) -> Result<Engine, String> {
    let get = vk
        .get_instance_proc_addr
        .ok_or_else(|| "Unity did not provide vkGetInstanceProcAddr".to_string())?;

    // Prefer device-level resolution for the device commands below.
    let dget: Option<GetDeviceProcAddr> = {
        let p = crate::vk_blit::resolve(get, vk.instance, b"vkGetDeviceProcAddr\0");
        if p.is_null() {
            None
        } else {
            // SAFETY: `p` is `vkGetDeviceProcAddr`.
            Some(unsafe { std::mem::transmute_copy::<*mut c_void, GetDeviceProcAddr>(&p) })
        }
    };
    log::info!(
        "[openxr-shim] vk init: gdpa={:?} device={:p}",
        dget.map(|f| f as usize),
        vk.device
    );

    // Every slot is a distinct function pointer type, so they are assigned one
    // by one; a single literal would be unreadable here.
    #[allow(clippy::field_reassign_with_default)]
    let mut fns: VkFns = {
        #[allow(clippy::field_reassign_with_default)]
        {
            VkFns::default()
        }
    };

    fns.GetDeviceQueue = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void, u32, u32, *mut *mut c_void)>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkGetDeviceQueue\0",
        )
    };
    fns.CreateCommandPool = unsafe {
        load_fn::<
            unsafe extern "C" fn(
                *mut c_void,
                *const c_void,
                *const c_void,
                *mut *mut c_void,
            ) -> i32,
        >(dget, vk.device, get, vk.instance, b"vkCreateCommandPool\0")
    };
    fns.AllocateCommandBuffers = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> i32>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkAllocateCommandBuffers\0",
        )
    };
    fns.BeginCommandBuffer = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void, *const c_void) -> i32>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkBeginCommandBuffer\0",
        )
    };
    fns.EndCommandBuffer = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void) -> i32>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkEndCommandBuffer\0",
        )
    };
    fns.CmdPipelineBarrier = unsafe {
        load_fn::<
            unsafe extern "C" fn(
                *mut c_void,
                u32,
                u32,
                u32,
                u32,
                *const c_void,
                u32,
                *const c_void,
                u32,
                *const c_void,
            ),
        >(dget, vk.device, get, vk.instance, b"vkCmdPipelineBarrier\0")
    };
    fns.CmdBlitImage = unsafe {
        load_fn::<
            unsafe extern "C" fn(
                *mut c_void,
                *mut c_void,
                i32,
                *mut c_void,
                i32,
                u32,
                *const c_void,
                i32,
            ),
        >(dget, vk.device, get, vk.instance, b"vkCmdBlitImage\0")
    };
    fns.CmdCopyImage = unsafe {
        load_fn::<
            unsafe extern "C" fn(
                *mut c_void,
                *mut c_void,
                i32,
                *mut c_void,
                i32,
                u32,
                *const c_void,
            ),
        >(dget, vk.device, get, vk.instance, b"vkCmdCopyImage\0")
    };
    fns.CreateBuffer = unsafe {
        load_fn::<
            unsafe extern "C" fn(
                *mut c_void,
                *const c_void,
                *const c_void,
                *mut *mut c_void,
            ) -> i32,
        >(dget, vk.device, get, vk.instance, b"vkCreateBuffer\0")
    };
    fns.GetBufferMemoryRequirements = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void)>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkGetBufferMemoryRequirements\0",
        )
    };
    fns.GetPhysicalDeviceMemoryProperties = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void, *mut c_void)>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkGetPhysicalDeviceMemoryProperties\0",
        )
    };
    fns.AllocateMemory = unsafe {
        load_fn::<
            unsafe extern "C" fn(
                *mut c_void,
                *const c_void,
                *const c_void,
                *mut *mut c_void,
            ) -> i32,
        >(dget, vk.device, get, vk.instance, b"vkAllocateMemory\0")
    };
    fns.BindBufferMemory = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, u64) -> i32>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkBindBufferMemory\0",
        )
    };
    fns.CmdCopyImageToBuffer = unsafe {
        load_fn::<
            unsafe extern "C" fn(*mut c_void, *mut c_void, i32, *mut c_void, u32, *const c_void),
        >(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkCmdCopyImageToBuffer\0",
        )
    };
    fns.CmdClearColorImage = unsafe {
        load_fn::<
            unsafe extern "C" fn(*mut c_void, *mut c_void, i32, *const c_void, u32, *const c_void),
        >(dget, vk.device, get, vk.instance, b"vkCmdClearColorImage\0")
    };
    fns.MapMemory = unsafe {
        load_fn::<
            unsafe extern "C" fn(*mut c_void, *mut c_void, u64, u64, u32, *mut *mut c_void) -> i32,
        >(dget, vk.device, get, vk.instance, b"vkMapMemory\0")
    };
    fns.UnmapMemory = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void, *mut c_void)>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkUnmapMemory\0",
        )
    };
    fns.CreateFence = unsafe {
        load_fn::<
            unsafe extern "C" fn(
                *mut c_void,
                *const c_void,
                *const c_void,
                *mut *mut c_void,
            ) -> i32,
        >(dget, vk.device, get, vk.instance, b"vkCreateFence\0")
    };
    fns.WaitForFences = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void, u32, *const *mut c_void, u32, u64) -> i32>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkWaitForFences\0",
        )
    };
    fns.ResetFences = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void, u32, *const *mut c_void) -> i32>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkResetFences\0",
        )
    };
    fns.DestroyFence = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void)>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkDestroyFence\0",
        )
    };
    fns.QueueSubmit = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void, u32, *const c_void, *mut c_void) -> i32>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkQueueSubmit\0",
        )
    };
    fns.QueueWaitIdle = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void) -> i32>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkQueueWaitIdle\0",
        )
    };
    fns.DestroyCommandPool = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void)>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkDestroyCommandPool\0",
        )
    };
    fns.DeviceWaitIdle = unsafe {
        load_fn::<unsafe extern "C" fn(*mut c_void) -> i32>(
            dget,
            vk.device,
            get,
            vk.instance,
            b"vkDeviceWaitIdle\0",
        )
    };

    if !fns.is_complete() {
        return Err(format!(
            "missing Vulkan entry points: {}",
            fns.missing().join(", ")
        ));
    }
    log::info!(
        "[openxr-shim] vk init: fns resolved (device={:p} queue={:p} family={})",
        vk.device,
        vk.graphics_queue,
        vk.queue_family_index
    );

    let create_pool = fns.CreateCommandPool.expect("checked");
    let alloc = fns.AllocateCommandBuffers.expect("checked");

    // Sanity-check the hand-off before allocating anything: ask the loader for
    // the queue that belongs to this device. If `vk.device` were not a real
    // `VkDevice`, this faults here instead of inside `vkCreateCommandPool`,
    // where the stack is much harder to read.
    if let Some(get_queue) = fns.GetDeviceQueue {
        let mut q: *mut c_void = std::ptr::null_mut();
        crate::crashlog::mark("vkGetDeviceQueue: enter");
        // SAFETY: device and family index come from Unity.
        unsafe { get_queue(vk.device, vk.queue_family_index, 0, &mut q) };
        crate::crashlog::mark("vkGetDeviceQueue: returned");
        log::info!(
            "[openxr-shim] vk init: GetDeviceQueue -> {:p} (Unity's queue {:p}, match={})",
            q,
            vk.graphics_queue,
            std::ptr::eq(q, vk.graphics_queue)
        );
    }

    let pool_info = CommandPoolCreateInfo {
        ty: vk_blit::VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
        next: std::ptr::null(),
        flags: COMMAND_POOL_RESET,
        queue_family_index: vk.queue_family_index,
    };
    let mut pool: *mut c_void = std::ptr::null_mut();
    log::info!(
        "[openxr-shim] vk init: CreateCommandPool fn={:p} device={:p} ty={} family={} flags={}",
        create_pool as usize as *const c_void,
        vk.device,
        pool_info.ty,
        pool_info.queue_family_index,
        pool_info.flags
    );
    crate::crashlog::mark("vkCreateCommandPool: enter");
    // SAFETY: pool_info is fully initialised and the device is live.
    let r = unsafe {
        create_pool(
            vk.device,
            &pool_info as *const _ as *const c_void,
            std::ptr::null(),
            &mut pool,
        )
    };
    crate::crashlog::mark("vkCreateCommandPool: returned");
    if r != VK_SUCCESS {
        return Err(format!("vkCreateCommandPool failed with {r}"));
    }
    log::info!("[openxr-shim] vk init: pool={pool:p}");

    let alloc_info = CommandBufferAllocateInfo {
        ty: vk_blit::VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        next: std::ptr::null(),
        command_pool: pool,
        level: 0, // VK_COMMAND_BUFFER_LEVEL_PRIMARY
        command_buffer_count: 1,
    };
    let mut cmd: *mut c_void = std::ptr::null_mut();
    crate::crashlog::mark("vkAllocateCommandBuffers: enter");
    // SAFETY: same as above.
    let r = unsafe {
        alloc(
            vk.device,
            &alloc_info as *const _ as *const c_void,
            &mut cmd,
        )
    };
    crate::crashlog::mark("vkAllocateCommandBuffers: returned");
    if r != VK_SUCCESS {
        return Err(format!("vkAllocateCommandBuffers failed with {r}"));
    }
    log::info!("[openxr-shim] vk init: cmd={cmd:p}");

    // Fence used to wait for our own submission only (see `Engine::fence`).
    let fence_info = FenceCreateInfo {
        ty: vk_blit::VK_STRUCTURE_TYPE_FENCE_CREATE_INFO,
        next: std::ptr::null(),
        flags: 0,
    };
    let create_fence = fns.CreateFence.expect("checked");
    let mut fence: *mut c_void = std::ptr::null_mut();
    crate::crashlog::mark("vkCreateFence: enter");
    // SAFETY: fully initialised struct, live device.
    let r = unsafe {
        create_fence(
            vk.device,
            &fence_info as *const _ as *const c_void,
            std::ptr::null(),
            &mut fence,
        )
    };
    crate::crashlog::mark("vkCreateFence: returned");
    if r != VK_SUCCESS {
        return Err(format!("vkCreateFence failed with {r}"));
    }
    log::info!("[openxr-shim] vk init: fence={fence:p}");

    // Unity's queue is already known; no need to fetch it if provided.
    let queue = if vk.graphics_queue.is_null() {
        let get_queue = fns.GetDeviceQueue.expect("checked");
        let mut q: *mut c_void = std::ptr::null_mut();
        // SAFETY: device is live and the family index came from Unity.
        unsafe { get_queue(vk.device, vk.queue_family_index, 0, &mut q) };
        q
    } else {
        vk.graphics_queue
    };

    crate::shim_debug!(
        "Vulkan blit engine ready (queue {:p}, pool {:p})",
        queue,
        pool
    );

    // SteamVR's OpenXR runtime shares swapchain images with its compositor
    // through Vulkan external memory/semaphores. It resolves those entry points
    // on *Unity's* device, so if Unity never enabled the extensions they come
    // back NULL and the runtime jumps through a null pointer. Log which of them
    // the device actually exposes.
    if let Some(dget_fn) = dget {
        for name in [
            b"vkGetMemoryFdKHR\0".as_slice(),
            b"vkGetSemaphoreFdKHR\0".as_slice(),
            b"vkGetMemoryFdPropertiesKHR\0".as_slice(),
            b"vkCmdCopyImage\0".as_slice(),
            // Timeline semaphores: SteamVR's OpenXR runtime
            // (`vrclient.so`) calls `vkWaitSemaphoresKHR` unconditionally.
            // The loader hands out a trampoline for the name, but if Unity
            // never enabled the extension the trampoline's dispatch slot is
            // NULL and the runtime jumps to address 0.
            b"vkWaitSemaphoresKHR\0".as_slice(),
            b"vkSignalSemaphoreKHR\0".as_slice(),
            b"vkGetSemaphoreCounterValueKHR\0".as_slice(),
            b"vkWaitSemaphores\0".as_slice(),
            b"vkCreateSemaphore\0".as_slice(),
        ] {
            // SAFETY: `name` is NUL-terminated, `vk.device` is Unity's device.
            let p = unsafe { dget_fn(vk.device, name.as_ptr() as *const i8) };
            log::info!(
                "[openxr-shim] vk init: device fn {} -> {}",
                String::from_utf8_lossy(&name[..name.len() - 1]),
                if p.is_null() {
                    "MISSING".to_string()
                } else {
                    format!("{p:p}")
                }
            );
        }
        // `vkGetDeviceProcAddr` happily returns the loader's trampoline for a
        // name the *device* does not actually provide; the trampoline then
        // jumps through a NULL dispatch slot. The trampoline for
        // `vkWaitSemaphoresKHR` reads slot 0x828 of the device dispatch table,
        // so read that slot directly to know whether the alias really exists.
        // SAFETY: same object layout the trampolines use.
        unsafe {
            let table = *(vk.device as *const usize) as *const u8;
            if !table.is_null() {
                let slot = *(table.add(0x828) as *const usize);
                log::info!(
                    "[openxr-shim] vk init: dispatch[0x828] (vkWaitSemaphoresKHR) = {slot:#x}{}",
                    if slot == 0 {
                        " <-- NULL, SteamVR would crash here (timeline layer inactive? check VK_LAYER_UNITYOPENXR_timeline in implicit_layer.d)"
                    } else {
                        ""
                    }
                );
            }
        }
    }

    let (probe_buffer, probe_memory) = create_probe(&fns, vk.device, vk.physical_device);
    let (probe_src_buffer, probe_src_memory) = create_probe(&fns, vk.device, vk.physical_device);
    log::info!(
        "[openxr-shim] vk init: readback probe {} (dst={:p} src={:p})",
        if probe_buffer.is_null() {
            "unavailable"
        } else {
            "ready"
        },
        probe_buffer,
        probe_src_buffer
    );

    Ok(Engine {
        fns,
        device: vk.device,
        queue,
        pool,
        cmd,
        fence,
        blits: 0,
        last_skip: None,
        probe_buffer,
        probe_memory,
        probe_src_buffer,
        probe_src_memory,
        physical: vk.physical_device,
    })
}

impl Engine {
    /// Map the probe buffer and log the mean colour of the block that was copied
    /// out of the swapchain image before we released it.
    ///
    /// `0` means we hand the runtime a black image, `~255` a white one: that is
    /// the difference between "the shim is at fault" and "the runtime/display
    /// path is".
    fn report_probe(&self) {
        let src = self.sample(self.probe_src_buffer, self.probe_src_memory);
        let dst = self.sample(self.probe_buffer, self.probe_memory);
        if src.is_none() && dst.is_none() {
            return;
        }
        static SAMPLES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SAMPLES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n <= 3 || n.is_multiple_of(600) {
            log::info!(
                "[openxr-shim] vk: readback unity_eye={} swapchain={} (0 = black) #{n}",
                src.map(|v| format!("{v:.1}"))
                    .unwrap_or_else(|| "n/a".to_string()),
                dst.map(|v| format!("{v:.1}"))
                    .unwrap_or_else(|| "n/a".to_string()),
            );
        }
    }

    /// Mean colour of the probe block in `buffer`, `None` when unusable.
    fn sample(&self, buffer: *mut c_void, memory: *mut c_void) -> Option<f64> {
        if buffer.is_null() || memory.is_null() {
            return None;
        }
        let (Some(map), Some(unmap)) = (self.fns.MapMemory, self.fns.UnmapMemory) else {
            return None;
        };
        let mut ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: host-visible coherent memory, PROBE_BYTES long.
        let code = unsafe { map(self.device, memory, 0, PROBE_BYTES as u64, 0, &mut ptr) };
        if code != VK_SUCCESS || ptr.is_null() {
            return None;
        }
        let mut sum = 0u64;
        // SAFETY: PROBE_BYTES readable bytes, format B8G8R8A8.
        unsafe {
            let base = ptr as *const u8;
            for texel in 0..(PROBE_BYTES / 4) {
                let b = *base.add(texel * 4) as u64;
                let g = *base.add(texel * 4 + 1) as u64;
                let r = *base.add(texel * 4 + 2) as u64;
                sum += b + g + r;
            }
            unmap(self.device, memory);
        }
        Some(sum as f64 / ((PROBE_BYTES / 4) as f64 * 3.0))
    }

    /// Submit the recorded command buffer and wait until it has actually
    /// executed.
    ///
    /// The wait is required: `xrEndFrame` hands the image to the compositor
    /// immediately afterwards, and OpenXR cannot be given a semaphore for a
    /// swapchain image. It waits on *our* fence only — never `vkQueueWaitIdle`,
    /// because the queue is shared with SteamVR's compositor and waiting for
    /// the whole queue stalls the frame loop to well under 1 fps.
    fn submit_and_wait(&self) -> bool {
        let (Some(submit_fn), Some(wait_fn), Some(reset_fn)) = (
            self.fns.QueueSubmit,
            self.fns.WaitForFences,
            self.fns.ResetFences,
        ) else {
            return false;
        };

        // The fence must be unsignalled before it is handed to `vkQueueSubmit`.
        // SAFETY: `fence` was created by `init` and is not in use.
        if unsafe { reset_fn(self.device, 1, &self.fence as *const *mut c_void) } != VK_SUCCESS {
            return false;
        }

        let submit = SubmitInfo {
            ty: vk_blit::VK_STRUCTURE_TYPE_SUBMIT_INFO,
            next: std::ptr::null(),
            wait_semaphore_count: 0,
            wait_semaphores: std::ptr::null(),
            wait_dst_stage_mask: std::ptr::null(),
            command_buffer_count: 1,
            command_buffers: &self.cmd as *const *mut c_void,
            signal_semaphore_count: 0,
            signal_semaphores: std::ptr::null(),
        };
        crate::crashlog::mark("vkQueueSubmit: enter");
        // SAFETY: command buffer is recorded and `fence` is reset.
        let sr = unsafe {
            submit_fn(
                self.queue,
                1,
                &submit as *const _ as *const c_void,
                self.fence,
            )
        };
        crate::crashlog::mark("vkQueueSubmit: returned");
        if sr != VK_SUCCESS {
            log::warn!("[openxr-shim] vk: vkQueueSubmit returned {sr}");
            return false;
        }

        // 1 s is far above a blit of two eye images; a timeout means the GPU is
        // wedged and returning `false` surfaces it instead of hanging forever.
        crate::crashlog::mark("vkWaitForFences: enter");
        let wr = unsafe {
            wait_fn(
                self.device,
                1,
                &self.fence as *const *mut c_void,
                1, // VK_TRUE: wait for all
                1_000_000_000,
            )
        };
        crate::crashlog::mark("vkWaitForFences: returned");
        if wr != VK_SUCCESS {
            log::warn!("[openxr-shim] vk: vkWaitForFences returned {wr}");
            return false;
        }
        true
    }

    /// Copy `src_image` into `dst_image`, laying out both for OpenXR after.
    ///
    /// `src` is a Unity render texture; `dst` is the OpenXR swapchain image,
    /// whose layout OpenXR expects to be `COLOR_ATTACHMENT_OPTIMAL` (i.e. the
    /// runtime will read it as-is after `xrEndFrame`).
    fn blit(
        &mut self,
        plan: BlitPlan,
        src_image: *mut c_void,
        dst_image: *mut c_void,
        rects: crate::vk_blit::BlitRect,
    ) -> bool {
        if !plan.needs_work() {
            return false;
        }

        let barrier = |image: *mut c_void, from: i32, to: i32, dst_access: u32, _dst_stage: u32| {
            ImageMemoryBarrier {
                ty: 45, // VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER
                next: std::ptr::null(),
                src_access_mask: VK_ACCESS_TRANSFER_WRITE_BIT,
                dst_access_mask: dst_access,
                old_layout: from,
                new_layout: to,
                src_queue_family_index: u32::MAX, // VK_QUEUE_FAMILY_IGNORED
                dst_queue_family_index: u32::MAX,
                image,
                subresource_range: ImageSubresourceRange {
                    aspect_mask: 1, // VK_IMAGE_ASPECT_COLOR_BIT
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                },
            }
        };

        // Source: take ownership for a transfer read.
        let src_barrier = barrier(
            src_image,
            VK_IMAGE_LAYOUT_UNDEFINED,
            VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
            VK_ACCESS_TRANSFER_WRITE_BIT,
            VK_PIPELINE_STAGE_TRANSFER_BIT,
        );
        // Destination: OpenXR gave us the image undefined for this frame.
        let dst_barrier = barrier(
            dst_image,
            VK_IMAGE_LAYOUT_UNDEFINED,
            VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
            VK_ACCESS_TRANSFER_WRITE_BIT,
            VK_PIPELINE_STAGE_TRANSFER_BIT,
        );

        let begin = CommandBufferBeginInfo {
            ty: vk_blit::VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
            next: std::ptr::null(),
            flags: 1, // VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT
            inheritance_info: std::ptr::null(),
        };

        // SAFETY: `cmd` was allocated from a pool created for this queue family
        // and is reset before reuse.
        unsafe {
            let (Some(begin_cb), Some(end_cb), Some(barrier_fn), Some(blit_fn)) = (
                self.fns.BeginCommandBuffer,
                self.fns.EndCommandBuffer,
                self.fns.CmdPipelineBarrier,
                self.fns.CmdBlitImage,
            ) else {
                return false;
            };

            if begin_cb(self.cmd, &begin as *const _ as *const c_void) != VK_SUCCESS {
                return false;
            }

            barrier_fn(
                self.cmd,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                0,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                2,
                &src_barrier as *const _ as *const c_void,
            );
            // The two barriers are contiguous in memory only by construction,
            // so emit the destination one separately.
            barrier_fn(
                self.cmd,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                0,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                1,
                &dst_barrier as *const _ as *const c_void,
            );

            let region = ImageBlit {
                src_subresource: [1, 0, 0, 1],
                src_offsets: [
                    Offset3D::default(),
                    Offset3D {
                        x: rects.src_extent.0,
                        y: rects.src_extent.1,
                        z: 1,
                    },
                ],
                dst_subresource: [1, 0, 0, 1],
                dst_offsets: [
                    Offset3D {
                        x: rects.dst_offset.0,
                        y: rects.dst_offset.1,
                        z: 0,
                    },
                    Offset3D {
                        x: rects.dst_offset.0 + rects.dst_extent.0,
                        y: rects.dst_offset.1 + rects.dst_extent.1,
                        z: 1,
                    },
                ],
            };

            // VK_FILTER_LINEAR = 1
            blit_fn(
                self.cmd,
                src_image,
                VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                dst_image,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                1,
                &region as *const _ as *const c_void,
                // VK_FILTER_LINEAR
                1,
            );

            // Hand the destination back in the layout OpenXR expects.
            let finalize = barrier(
                dst_image,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                VK_ACCESS_TRANSFER_WRITE_BIT,
                VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
            );
            barrier_fn(
                self.cmd,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                0,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                1,
                &finalize as *const _ as *const c_void,
            );

            if end_cb(self.cmd) != VK_SUCCESS {
                return false;
            }
        }
        // Recorded: submit and wait for the copy to complete.
        if !self.submit_and_wait() {
            return false;
        }

        self.blits += 1;
        true
    }

    /// Copy several sources into one destination image in a single command
    /// buffer. The destination barrier is emitted once, so a second copy cannot
    /// clobber the first by transitioning the image from `UNDEFINED` again.
    fn blit_multi(&mut self, dst_image: *mut c_void, items: &[BlitItem]) -> bool {
        let active: Vec<&BlitItem> = items.iter().filter(|item| item.plan.needs_work()).collect();
        if active.is_empty() {
            return false;
        }
        let first = self.blits == 0;

        let barrier = |image: *mut c_void,
                       from: i32,
                       to: i32,
                       src_access: u32,
                       dst_access: u32|
         -> ImageMemoryBarrier {
            ImageMemoryBarrier {
                ty: 45,
                next: std::ptr::null(),
                src_access_mask: src_access,
                dst_access_mask: dst_access,
                old_layout: from,
                new_layout: to,
                src_queue_family_index: u32::MAX,
                dst_queue_family_index: u32::MAX,
                image,
                subresource_range: ImageSubresourceRange {
                    aspect_mask: 1,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                },
            }
        };

        // `VK_ACCESS_TRANSFER_READ_BIT` — reading a source image.
        const TRANSFER_READ: u32 = 0x800;

        let begin = CommandBufferBeginInfo {
            ty: vk_blit::VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
            next: std::ptr::null(),
            flags: 1,
            inheritance_info: std::ptr::null(),
        };

        // SAFETY: `cmd` belongs to this queue family and is reset before reuse.
        unsafe {
            let (Some(begin_cb), Some(end_cb), Some(barrier_fn), Some(blit_fn)) = (
                self.fns.BeginCommandBuffer,
                self.fns.EndCommandBuffer,
                self.fns.CmdPipelineBarrier,
                self.fns.CmdBlitImage,
            ) else {
                return false;
            };
            crate::crashlog::mark("vkBeginCommandBuffer: enter");
            if begin_cb(self.cmd, &begin as *const _ as *const c_void) != VK_SUCCESS {
                return false;
            }
            crate::crashlog::mark("vkBeginCommandBuffer: ok");

            // Destination: fresh OpenXR image, take ownership for transfer once.
            if first {
                log::info!("[openxr-shim] vk: begin ok, dst barrier ({:p})", dst_image);
            }
            let dst_barrier = barrier(
                dst_image,
                VK_IMAGE_LAYOUT_UNDEFINED,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                0,
                VK_ACCESS_TRANSFER_WRITE_BIT,
            );
            barrier_fn(
                self.cmd,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                0,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                1,
                &dst_barrier as *const _ as *const c_void,
            );

            for item in &active {
                let (src_image, src_layout, rects, src_slice) =
                    (&item.src_image, item.src_layout, item.rects, item.src_slice);
                // `access_texture` runs in ObserveOnly mode, so Unity does not
                // track/transition the eye texture's layout and reports 0
                // (VK_IMAGE_LAYOUT_UNDEFINED). Transitioning *from* UNDEFINED is
                // allowed to discard the image contents - which is exactly what
                // happened: every readback was black while a clear test proved
                // the copy path worked. Unity rendered each eye as a colour
                // attachment, so we declare that as the true source layout.
                const VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL: i32 = 2;
                let from_layout = if src_layout == 0 {
                    VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL
                } else {
                    src_layout
                };
                if first {
                    log::info!(
                        "[openxr-shim] vk: src layout reported={} using={}",
                        item.src_layout,
                        from_layout
                    );
                }
                let src_barrier = ImageMemoryBarrier {
                    subresource_range: ImageSubresourceRange {
                        base_array_layer: src_slice,
                        layer_count: 1,
                        ..dst_barrier.subresource_range
                    },
                    ..barrier(
                        *src_image,
                        from_layout,
                        VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        0,
                        TRANSFER_READ,
                    )
                };
                barrier_fn(
                    self.cmd,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    0,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    1,
                    &src_barrier as *const _ as *const c_void,
                );
                // DIAGNOSTIC: paint the source with a known colour before we
                // read it. If the readback then shows this colour, the copy and
                // readback path are sound and Unity simply is not drawing into
                // the texture. Gated so normal runs are untouched.
                if std::env::var_os("UNITY_OPENXR_SHIM_CLEAR_TEST").is_some() {
                    if let Some(clear_fn) = self.fns.CmdClearColorImage {
                        let range = ImageSubresourceRange {
                            aspect_mask: 1,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        };
                        let to_dst = barrier(
                            *src_image,
                            VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                            VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                            TRANSFER_READ,
                            VK_ACCESS_TRANSFER_WRITE_BIT,
                        );
                        barrier_fn(
                            self.cmd,
                            VK_PIPELINE_STAGE_TRANSFER_BIT,
                            VK_PIPELINE_STAGE_TRANSFER_BIT,
                            0,
                            0,
                            std::ptr::null(),
                            0,
                            std::ptr::null(),
                            1,
                            &to_dst as *const _ as *const c_void,
                        );
                        // B8G8R8A8: B=0.5 G=0.25 R=0.125 -> mean ~ 0.29*255 ~ 74.
                        let color: [f32; 4] = [0.5, 0.25, 0.125, 1.0];
                        clear_fn(
                            self.cmd,
                            *src_image,
                            VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                            color.as_ptr() as *const c_void,
                            1,
                            &range as *const _ as *const c_void,
                        );
                        let back = barrier(
                            *src_image,
                            VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                            VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                            VK_ACCESS_TRANSFER_WRITE_BIT,
                            TRANSFER_READ,
                        );
                        barrier_fn(
                            self.cmd,
                            VK_PIPELINE_STAGE_TRANSFER_BIT,
                            VK_PIPELINE_STAGE_TRANSFER_BIT,
                            0,
                            0,
                            std::ptr::null(),
                            0,
                            std::ptr::null(),
                            1,
                            &back as *const _ as *const c_void,
                        );
                    }
                }
                // Sample Unity's texture: it is already in TRANSFER_SRC_OPTIMAL.
                // Legal only if Unity created it with SAMPLED/transfer usage,
                // which `RenderTextureDesc::flags` now requests. Diagnostics
                // only: off unless explicitly asked for, it stalls the frame.
                if probe_enabled() && !self.probe_src_buffer.is_null() {
                    if let Some(copy_buf) = self.fns.CmdCopyImageToBuffer {
                        let probe = BufferImageCopy {
                            buffer_offset: 0,
                            buffer_row_length: 0,
                            buffer_image_height: 0,
                            image_subresource: full_layer(),
                            image_offset: Offset3D { x: 1, y: 1, z: 0 },
                            image_extent: ImageExtent3D {
                                width: PROBE,
                                height: PROBE,
                                depth: 1,
                            },
                        };
                        copy_buf(
                            self.cmd,
                            *src_image,
                            VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                            self.probe_src_buffer,
                            1,
                            &probe as *const _ as *const c_void,
                        );
                    }
                }
                let region = ImageBlit {
                    // `[aspect, mip, baseArrayLayer, layerCount]`: the right
                    // eye lives in layer 1 of a single-pass instanced array.
                    src_subresource: [1, 0, src_slice, 1],
                    src_offsets: [
                        Offset3D::default(),
                        Offset3D {
                            x: rects.src_extent.0,
                            y: rects.src_extent.1,
                            z: 1,
                        },
                    ],
                    dst_subresource: [1, 0, 0, 1],
                    dst_offsets: [
                        Offset3D {
                            x: rects.dst_offset.0,
                            y: rects.dst_offset.1,
                            z: 0,
                        },
                        Offset3D {
                            x: rects.dst_offset.0 + rects.dst_extent.0,
                            y: rects.dst_offset.1 + rects.dst_extent.1,
                            z: 1,
                        },
                    ],
                };
                if first {
                    log::info!(
                        "[openxr-shim] vk: blit src={:p} dst={:p} src_extent={:?} dst_off={:?} same_size={}",
                        *src_image, dst_image, rects.src_extent, rects.dst_offset,
                        rects.src_extent == rects.dst_extent
                    );
                }
                // Equal extents and equal formats (the shim forces the swapchain
                // to Unity's format) means a plain copy: no scaling, no format
                // conversion, and `vkCmdCopyImage` is supported for packed
                // formats where `vkCmdBlitImage` may silently do nothing.
                if rects.src_extent == rects.dst_extent {
                    if let Some(copy_fn) = self.fns.CmdCopyImage {
                        let region = image_copy_region(rects, src_slice);
                        crate::crashlog::mark("vkCmdCopyImage: enter");
                        copy_fn(
                            self.cmd,
                            *src_image,
                            VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                            dst_image,
                            VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                            1,
                            &region as *const _ as *const c_void,
                        );
                        crate::crashlog::mark("vkCmdCopyImage: ok");
                        continue;
                    }
                }
                crate::crashlog::mark("vkCmdBlitImage: enter");
                blit_fn(
                    self.cmd,
                    *src_image,
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                    dst_image,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    1,
                    &region as *const _ as *const c_void,
                    1,
                );
                crate::crashlog::mark("vkCmdBlitImage: ok");
            }

            // Read back a block of the destination so the log can prove what we
            // hand to the runtime. Done while the image is still in
            // TRANSFER_DST_OPTIMAL: bounce it through TRANSFER_SRC_OPTIMAL.
            // Diagnostics only (see `probe_enabled`): two extra barriers plus a
            // host readback per frame.
            if probe_enabled() && !self.probe_buffer.is_null() {
                let to_src = barrier(
                    dst_image,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    TRANSFER_READ,
                );
                barrier_fn(
                    self.cmd,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    0,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    1,
                    &to_src as *const _ as *const c_void,
                );
                if let Some(copy_buf) = self.fns.CmdCopyImageToBuffer {
                    let region = BufferImageCopy {
                        buffer_offset: 0,
                        buffer_row_length: 0,
                        buffer_image_height: 0,
                        image_subresource: full_layer(),
                        image_offset: Offset3D {
                            x: 100,
                            y: 100,
                            z: 0,
                        },
                        image_extent: ImageExtent3D {
                            width: PROBE,
                            height: PROBE,
                            depth: 1,
                        },
                    };
                    copy_buf(
                        self.cmd,
                        dst_image,
                        VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                        self.probe_buffer,
                        1,
                        &region as *const _ as *const c_void,
                    );
                }
                let back = barrier(
                    dst_image,
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    TRANSFER_READ,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                );
                barrier_fn(
                    self.cmd,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    VK_PIPELINE_STAGE_TRANSFER_BIT,
                    0,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    1,
                    &back as *const _ as *const c_void,
                );
            }

            let finalize = barrier(
                dst_image,
                VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
                VK_ACCESS_TRANSFER_WRITE_BIT,
                VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
            );
            barrier_fn(
                self.cmd,
                VK_PIPELINE_STAGE_TRANSFER_BIT,
                VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                0,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                1,
                &finalize as *const _ as *const c_void,
            );

            if end_cb(self.cmd) != VK_SUCCESS {
                return false;
            }
        }
        // Recorded: submit and wait for the copies to complete.
        if !self.submit_and_wait() {
            return false;
        }

        self.blits += 1;
        true
    }
}

/// One copy resolved from a [`BlitRequest`] and ready to record.
struct BlitItem {
    plan: BlitPlan,
    src_image: *mut c_void,
    src_layout: i32,
    /// Array layer of `src_image` this eye was rendered into.
    src_slice: u32,
    rects: crate::vk_blit::BlitRect,
}

/// One frame's blit request.
pub struct BlitRequest {
    pub src_image: u64,
    /// Array layer of `src_image` to read (`0` unless the eye textures are one
    /// single-pass instanced array).
    pub src_slice: u32,
    pub src_format: i32,
    pub src_layout: i32,
    pub src_extent: (u32, u32),
    pub dst_image: u64,
    pub dst_format: i32,
    pub dst_extent: (u32, u32),
    pub layout: StereoLayout,
    pub eye: usize,
}

/// Execute the blit for one frame, initialising the engine on first use.
///
/// Returns `true` when pixels were actually copied. Never panics: any Vulkan
/// problem disables the engine and is reported once via
/// [`unavailable_reason`].
pub fn run(vk: Option<&UnityVulkanInstance>, req: &BlitRequest) -> bool {
    let plan = vk_blit::plan(
        req.src_image,
        req.dst_image,
        req.src_format,
        req.dst_format,
        req.src_extent,
        req.dst_extent,
    );

    if !plan.needs_work() {
        crate::shim_debug!("blit skipped: {plan:?}");
        return false;
    }

    let Some(vk) = vk else {
        return false;
    };

    let mut guard = ENGINE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        // SAFETY: `vk` is Unity's live instance, handed over in UnityPluginLoad.
        match unsafe { init(vk) } {
            Ok(engine) => {
                *INIT_FAILED.lock().unwrap_or_else(|e| e.into_inner()) = None;
                *guard = Some(engine);
            }
            Err(reason) => {
                crate::shim_debug!("blit engine unavailable: {reason}");
                *INIT_FAILED.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
                return false;
            }
        }
    }

    let Some(engine) = guard.as_mut() else {
        return false;
    };
    let rects = vk_blit::blit_rect(req.layout, req.eye, req.src_extent, req.dst_extent);
    engine.blit(
        plan,
        req.src_image as *mut c_void,
        req.dst_image as *mut c_void,
        rects,
    )
}

/// Execute several blits into one destination image in a single submission.
///
/// Used for stereo: left and right eye textures share the side-by-side OpenXR
/// swapchain image. Never panics; Vulkan failures disable the engine and are
/// reported once via [`unavailable_reason`].
pub fn run_stereo(vk: Option<&UnityVulkanInstance>, reqs: &[BlitRequest]) -> bool {
    let Some(first) = reqs.first() else {
        return false;
    };
    let dst_image = first.dst_image as *mut c_void;

    let items: Vec<BlitItem> = reqs
        .iter()
        .map(|req| BlitItem {
            plan: vk_blit::plan(
                req.src_image,
                req.dst_image,
                req.src_format,
                req.dst_format,
                req.src_extent,
                req.dst_extent,
            ),
            src_image: req.src_image as *mut c_void,
            src_layout: req.src_layout,
            src_slice: req.src_slice,
            rects: vk_blit::blit_rect(req.layout, req.eye, req.src_extent, req.dst_extent),
        })
        .collect();

    if items.iter().all(|item| !item.plan.needs_work()) {
        crate::shim_debug!("stereo blit skipped: no work");
        return false;
    }

    let Some(vk) = vk else {
        return false;
    };

    let mut guard = ENGINE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        log::info!(
            "[openxr-shim] vk: initialising engine ({} item(s))",
            items.len()
        );
        // SAFETY: `vk` is Unity's live instance, handed over in UnityPluginLoad.
        match unsafe { init(vk) } {
            Ok(engine) => {
                *INIT_FAILED.lock().unwrap_or_else(|e| e.into_inner()) = None;
                *guard = Some(engine);
            }
            Err(reason) => {
                crate::shim_debug!("blit engine unavailable: {reason}");
                *INIT_FAILED.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
                return false;
            }
        }
    }

    let Some(engine) = guard.as_mut() else {
        return false;
    };
    engine.blit_multi(dst_image, &items)
}

/// Drop the engine (session teardown / plugin unload). Safe to call when
/// uninitialised, and safe to call while a blit is in flight: the fence is
/// waited on first, so Unity can destroy its `VkDevice` right after.
pub fn shutdown() {
    let mut guard = ENGINE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(mut engine) = guard.take() {
        // If our own submission is still running, its command buffer references
        // the swapchain image and the fence. Destroying either underneath it
        // faults inside the driver — exactly the kind of teardown crash that
        // looks like a random `Unknown` frame in the editor.
        if !engine.fence.is_null() {
            if let Some(wait) = engine.fns.WaitForFences {
                // SAFETY: fence was created from this device; a bounded wait
                // keeps unload from hanging forever on a wedged GPU.
                let wr = unsafe {
                    wait(
                        engine.device,
                        1,
                        &engine.fence as *const *mut c_void,
                        1,
                        500_000_000,
                    )
                };
                if wr != VK_SUCCESS {
                    log::warn!("[openxr-shim] vk: unload fence wait returned {wr}");
                }
            }
            if let Some(destroy) = engine.fns.DestroyFence {
                // SAFETY: the fence is signalled or the wait timed out; the
                // device still owns it.
                unsafe { destroy(engine.device, engine.fence, std::ptr::null()) };
            }
            engine.fence = std::ptr::null_mut();
        }
        if !engine.pool.is_null() {
            if let Some(destroy) = engine.fns.DestroyCommandPool {
                // SAFETY: the pool was created from this device. Its command
                // buffers (including `cmd`) die with it, so they are not
                // destroyed separately.
                unsafe { destroy(engine.device, engine.pool, std::ptr::null()) };
            }
            engine.pool = std::ptr::null_mut();
        }
        engine.cmd = std::ptr::null_mut();
        engine.queue = std::ptr::null_mut();
        engine.device = std::ptr::null_mut();
        crate::shim_debug!("blit engine destroyed after {} copy(ies)", engine.blits);
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn image_copy_reads_requested_source_array_layer() {
        let rects = crate::vk_blit::BlitRect {
            src_offset: (0, 0),
            src_extent: (2204, 2352),
            dst_offset: (2204, 0),
            dst_extent: (2204, 2352),
        };
        let region = image_copy_region(rects, 1);

        assert_eq!(region.src_subresource, [1, 0, 1, 1]);
        assert_eq!(region.dst_subresource, [1, 0, 0, 1]);
        assert_eq!((region.dst_offset.x, region.dst_offset.y), (2204, 0));
    }

    #[test]
    fn vulkan_blit_structs_match_the_api() {
        // VkImageSubresourceLayers is 4x u32 (16 bytes), not 6.
        assert_eq!(std::mem::size_of::<ImageBlit>(), 80);
        assert_eq!(std::mem::size_of::<Offset3D>(), 12);
    }

    #[test]
    fn vulkan_structure_types_are_correct() {
        // Wire values from vulkan_core.h; an off-by-one makes drivers fault.
        assert_eq!(vk_blit::VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, 39);
        assert_eq!(vk_blit::VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, 40);
        assert_eq!(vk_blit::VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO, 42);
        assert_eq!(vk_blit::VK_STRUCTURE_TYPE_SUBMIT_INFO, 4);
    }
}
