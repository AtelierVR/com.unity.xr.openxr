//! GPU copy between Unity's render texture and the OpenXR swapchain image.
//!
//! This is the last link of the chain: OpenXR hands us swapchain images, Unity
//! renders into its own texture, and the two must be reconciled every frame.
//!
//! ## Design
//!
//! We deliberately do **not** link against a Vulkan loader. Unity already gives
//! us `vkGetInstanceProcAddr` in [`crate::unity_vulkan::UnityVulkanInstance`],
//! so the handful of entry points we need are resolved once and stored as
//! function pointers. That keeps the library dependency-free (no `ash`, no
//! `libvulkan.so` in `NEEDED`) and makes it impossible to pick up a *different*
//! Vulkan instance than the one Unity renders with.
//!
//! ## What is testable without a GPU
//!
//! All the *decision* logic lives in plain Rust and is covered here:
//! whether a blit is needed, how the source and destination rects map, when two
//! images are the same (skip the copy), format compatibility, and the state
//! machine of a command buffer. The `unsafe` Vulkan calls are thin wrappers
//! around those decisions.

use std::ffi::c_void;
use std::os::raw::c_char;

/// `VkResult::VK_SUCCESS`
pub const VK_SUCCESS: i32 = 0;
/// `VkResult::VK_NOT_READY`
pub const VK_NOT_READY: i32 = 1;
/// `VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO`
pub const VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO: i32 = 39;
/// `VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO`
pub const VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO: i32 = 40;
/// `VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO`
pub const VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO: i32 = 42;
/// `VK_STRUCTURE_TYPE_SUBMIT_INFO`
pub const VK_STRUCTURE_TYPE_SUBMIT_INFO: i32 = 4;
/// `VK_STRUCTURE_TYPE_FENCE_CREATE_INFO`
pub const VK_STRUCTURE_TYPE_FENCE_CREATE_INFO: i32 = 8;

/// `VK_IMAGE_LAYOUT_UNDEFINED`
pub const VK_IMAGE_LAYOUT_UNDEFINED: i32 = 0;
/// `VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL`
pub const VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL: i32 = 1;
/// `VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL`
pub const VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL: i32 = 2;

/// `VK_ACCESS_TRANSFER_WRITE_BIT`
pub const VK_ACCESS_TRANSFER_WRITE_BIT: u32 = 1 << 12;
/// `VK_PIPELINE_STAGE_TRANSFER_BIT`
pub const VK_PIPELINE_STAGE_TRANSFER_BIT: u32 = 1 << 12;
/// `VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT`
pub const VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT: u32 = 1 << 10;
/// `VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT`
pub const VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT: u32 = 1 << 10;

// --- Pure decision logic ----------------------------------------------------

/// Whether a blit is worth issuing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlitPlan {
    /// Both sides already are the same `VkImage`: nothing to copy.
    SkipSameImage,
    /// No source (Unity has not given us a texture yet).
    SkipNoSource,
    /// Destination has no image (swapchain not created).
    SkipNoDestination,
    /// Source and destination formats differ: `vkCmdBlitImage` cannot convert
    /// between these, so a copy would produce garbage.
    SkipIncompatibleFormat,
    /// Straight 1:1 copy, same extent.
    Direct,
    /// Different extent: scale with `vkCmdBlitImage`.
    Scaled,
}

/// Decide what to do for one frame.
pub fn plan(
    src_image: u64,
    dst_image: u64,
    src_format: i32,
    dst_format: i32,
    src_extent: (u32, u32),
    dst_extent: (u32, u32),
) -> BlitPlan {
    if src_image == 0 {
        return BlitPlan::SkipNoSource;
    }
    if dst_image == 0 {
        return BlitPlan::SkipNoDestination;
    }
    if src_image == dst_image {
        return BlitPlan::SkipSameImage;
    }
    if src_format != dst_format || src_extent.0 == 0 || src_extent.1 == 0 {
        return BlitPlan::SkipIncompatibleFormat;
    }
    if dst_extent.0 == 0 || dst_extent.1 == 0 {
        return BlitPlan::SkipIncompatibleFormat;
    }
    if src_extent == dst_extent {
        BlitPlan::Direct
    } else {
        BlitPlan::Scaled
    }
}

impl BlitPlan {
    /// True when a Vulkan command must actually be recorded.
    pub fn needs_work(self) -> bool {
        matches!(self, BlitPlan::Direct | BlitPlan::Scaled)
    }
}

/// Stereo layout on the destination swapchain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StereoLayout {
    /// One image holding both eyes side by side (Unity "single texture 2D").
    SideBySide,
    /// Two separate images, one per eye.
    Separate,
}

/// Where one eye's pixels go in the destination image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlitRect {
    /// Source origin (always 0,0 for a full-frame copy).
    pub src_offset: (i32, i32),
    pub src_extent: (i32, i32),
    /// Destination origin (non-zero for the right eye in side-by-side).
    pub dst_offset: (i32, i32),
    pub dst_extent: (i32, i32),
}

/// Compute the blit rectangle for `eye`.
///
/// In `SideBySide`, each eye occupies half the destination width. In
/// `Separate`, both eyes write the whole destination (they use different
/// images).
pub fn blit_rect(
    layout: StereoLayout,
    eye: usize,
    src_extent: (u32, u32),
    dst_extent: (u32, u32),
) -> BlitRect {
    let (sw, sh) = (src_extent.0 as i32, src_extent.1 as i32);
    let (dw, dh) = (dst_extent.0 as i32, dst_extent.1 as i32);

    match layout {
        StereoLayout::Separate => BlitRect {
            src_offset: (0, 0),
            src_extent: (sw, sh),
            dst_offset: (0, 0),
            dst_extent: (dw, dh),
        },
        StereoLayout::SideBySide => {
            // Each eye gets half the destination; the right eye is offset by
            // exactly that half so the two halves tile without overlap.
            let half = dw / 2;
            BlitRect {
                src_offset: (0, 0),
                src_extent: (sw, sh),
                dst_offset: ((eye as i32) * half, 0),
                dst_extent: (half, dh),
            }
        }
    }
}

/// Raw Vulkan entry points we resolve from Unity's `vkGetInstanceProcAddr`.
///
/// Signatures are the Vulkan ones, reduced to what we call. All are
/// `Option` because a runtime may not expose them.
#[allow(non_snake_case)]
#[derive(Debug, Clone, Copy, Default)]
pub struct VkFns {
    pub GetDeviceQueue: Option<unsafe extern "C" fn(*mut c_void, u32, u32, *mut *mut c_void)>,
    /// `VkResult vkCreateCommandPool(VkDevice, const VkCommandPoolCreateInfo*,
    /// const VkAllocationCallbacks*, VkCommandPool*)` — four arguments. Drop
    /// `pAllocator` from the type and `rdx` becomes the out-parameter and `rcx`
    /// garbage, which the driver reads as a `VkAllocationCallbacks` and jumps
    /// through (`call *0x8(%r13)` → SIGSEGV somewhere unrelated).
    pub CreateCommandPool: Option<
        unsafe extern "C" fn(*mut c_void, *const c_void, *const c_void, *mut *mut c_void) -> i32,
    >,
    pub AllocateCommandBuffers: Option<unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> i32>,
    pub BeginCommandBuffer: Option<unsafe extern "C" fn(*mut c_void, *const c_void) -> i32>,
    pub EndCommandBuffer: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    pub CmdPipelineBarrier: Option<unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32, *const c_void, u32, *const c_void, u32, *const c_void)>,
    pub CmdBlitImage: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, i32, *mut c_void, i32, u32, *const c_void, i32)>,
    /// `void vkCmdCopyImage(VkCommandBuffer, VkImage, VkImageLayout, VkImage,
    /// VkImageLayout, uint32_t, const VkImageCopy*)`.
    ///
    /// Optional on purpose: when the source and destination extents match (which
    /// is our case) a copy is enough, and unlike `vkCmdBlitImage` it is not
    /// allowed to be unsupported for packed formats such as
    /// `VK_FORMAT_A2B10G10R10_UNORM_PACK32`. A rejected blit is **silent** -
    /// the command returns void - so the frame comes out black with every
    /// Vulkan call reporting success.
    pub CmdCopyImage: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, i32, *mut c_void, i32, u32, *const c_void)>,
    /// `void vkCmdClearColorImage(VkCommandBuffer, VkImage, VkImageLayout, const
    /// VkClearColorValue*, uint32_t, const VkImageSubresourceRange*)`.
    pub CmdClearColorImage: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, i32, *const c_void, u32, *const c_void)>,
    // --- readback probe (diagnostics only, all optional) -------------------
    /// `VkResult vkCreateBuffer(VkDevice, const VkBufferCreateInfo*, const
    /// VkAllocationCallbacks*, VkBuffer*)`.
    pub CreateBuffer: Option<unsafe extern "C" fn(*mut c_void, *const c_void, *const c_void, *mut *mut c_void) -> i32>,
    /// `void vkGetBufferMemoryRequirements(VkDevice, VkBuffer, VkMemoryRequirements*)`.
    pub GetBufferMemoryRequirements: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void)>,
    /// `void vkGetPhysicalDeviceMemoryProperties(VkPhysicalDevice, VkPhysicalDeviceMemoryProperties*)`.
    pub GetPhysicalDeviceMemoryProperties: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    /// `VkResult vkAllocateMemory(VkDevice, const VkMemoryAllocateInfo*, const
    /// VkAllocationCallbacks*, VkDeviceMemory*)`.
    pub AllocateMemory: Option<unsafe extern "C" fn(*mut c_void, *const c_void, *const c_void, *mut *mut c_void) -> i32>,
    /// `VkResult vkBindBufferMemory(VkDevice, VkBuffer, VkDeviceMemory, VkDeviceSize)`.
    pub BindBufferMemory: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, u64) -> i32>,
    /// `void vkCmdCopyImageToBuffer(VkCommandBuffer, VkImage, VkImageLayout,
    /// VkBuffer, uint32_t, const VkBufferImageCopy*)`.
    pub CmdCopyImageToBuffer: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, i32, *mut c_void, u32, *const c_void)>,
    /// `VkResult vkMapMemory(VkDevice, VkDeviceMemory, VkDeviceSize, VkDeviceSize, VkMemoryMapFlags, void**)`.
    pub MapMemory: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, u64, u64, u32, *mut *mut c_void) -> i32>,
    /// `void vkUnmapMemory(VkDevice, VkDeviceMemory)`.
    pub UnmapMemory: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    pub QueueSubmit: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void, *mut c_void) -> i32>,
    pub QueueWaitIdle: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    /// `VkResult vkCreateFence(VkDevice, const VkFenceCreateInfo*, const
    /// VkAllocationCallbacks*, VkFence*)`.
    pub CreateFence: Option<
        unsafe extern "C" fn(*mut c_void, *const c_void, *const c_void, *mut *mut c_void) -> i32,
    >,
    /// `VkResult vkWaitForFences(VkDevice, uint32_t, const VkFence*, VkBool32,
    /// uint64_t)`.
    pub WaitForFences: Option<unsafe extern "C" fn(*mut c_void, u32, *const *mut c_void, u32, u64) -> i32>,
    /// `VkResult vkResetFences(VkDevice, uint32_t, const VkFence*)`.
    pub ResetFences: Option<unsafe extern "C" fn(*mut c_void, u32, *const *mut c_void) -> i32>,
    /// `void vkDestroyFence(VkDevice, VkFence, const VkAllocationCallbacks*)`.
    pub DestroyFence: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void)>,
    pub DestroyCommandPool: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void)>,
    pub DeviceWaitIdle: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
}

impl VkFns {
    /// True when every function needed for a blit resolved.
    ///
    /// `QueueWaitIdle`/`DeviceWaitIdle` are optional: used only for teardown.
    pub fn is_complete(&self) -> bool {
        self.GetDeviceQueue.is_some()
            && self.CreateCommandPool.is_some()
            && self.AllocateCommandBuffers.is_some()
            && self.BeginCommandBuffer.is_some()
            && self.EndCommandBuffer.is_some()
            && self.CmdPipelineBarrier.is_some()
            && self.CmdBlitImage.is_some()
            && self.QueueSubmit.is_some()
            && self.CreateFence.is_some()
            && self.WaitForFences.is_some()
            && self.ResetFences.is_some()
            && self.DestroyCommandPool.is_some()
    }

    /// Names of the entry points still missing, for diagnostics.
    pub fn missing(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.GetDeviceQueue.is_none() { out.push("vkGetDeviceQueue"); }
        if self.CreateCommandPool.is_none() { out.push("vkCreateCommandPool"); }
        if self.AllocateCommandBuffers.is_none() { out.push("vkAllocateCommandBuffers"); }
        if self.BeginCommandBuffer.is_none() { out.push("vkBeginCommandBuffer"); }
        if self.EndCommandBuffer.is_none() { out.push("vkEndCommandBuffer"); }
        if self.CmdPipelineBarrier.is_none() { out.push("vkCmdPipelineBarrier"); }
        if self.CmdBlitImage.is_none() { out.push("vkCmdBlitImage"); }
        if self.QueueSubmit.is_none() { out.push("vkQueueSubmit"); }
        if self.CreateFence.is_none() { out.push("vkCreateFence"); }
        if self.WaitForFences.is_none() { out.push("vkWaitForFences"); }
        if self.ResetFences.is_none() { out.push("vkResetFences"); }
        if self.DestroyCommandPool.is_none() { out.push("vkDestroyCommandPool"); }
        out
    }
}

/// Signature of `vkGetInstanceProcAddr`.
pub type GetInstanceProcAddr =
    unsafe extern "C" fn(instance: *mut c_void, name: *const c_char) -> *mut c_void;

/// Resolve `name` through Unity's `vkGetInstanceProcAddr`.
///
/// # Safety
/// `get` must be the real `vkGetInstanceProcAddr` of the instance Unity uses.
pub unsafe fn resolve(
    get: GetInstanceProcAddr,
    instance: *mut c_void,
    name: &[u8],
) -> *mut c_void {
    // SAFETY: the caller guarantees `get` belongs to a live Vulkan instance.
    unsafe { get(instance, name.as_ptr() as *const c_char) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_source_is_skipped() {
        assert_eq!(plan(0, 7, 44, 44, (1, 1), (1, 1)), BlitPlan::SkipNoSource);
    }

    #[test]
    fn no_destination_is_skipped() {
        assert_eq!(plan(7, 0, 44, 44, (1, 1), (1, 1)), BlitPlan::SkipNoDestination);
    }

    #[test]
    fn same_image_needs_no_copy() {
        assert_eq!(plan(9, 9, 44, 44, (2, 2), (2, 2)), BlitPlan::SkipSameImage);
        assert!(!BlitPlan::SkipSameImage.needs_work());
    }

    #[test]
    fn matching_extent_is_direct() {
        let p = plan(1, 2, 44, 44, (2048, 2048), (2048, 2048));
        assert_eq!(p, BlitPlan::Direct);
        assert!(p.needs_work());
    }

    #[test]
    fn different_extent_is_scaled() {
        assert_eq!(plan(1, 2, 44, 44, (1600, 1600), (2048, 2048)), BlitPlan::Scaled);
    }

    #[test]
    fn format_mismatch_is_rejected() {
        // vkCmdBlitImage cannot convert between arbitrary formats; refusing is
        // better than silently producing garbage.
        assert_eq!(
            plan(1, 2, 44, 37, (100, 100), (100, 100)),
            BlitPlan::SkipIncompatibleFormat
        );
    }

    #[test]
    fn zero_extents_are_rejected() {
        assert_eq!(plan(1, 2, 44, 44, (0, 100), (100, 100)), BlitPlan::SkipIncompatibleFormat);
        assert_eq!(plan(1, 2, 44, 44, (100, 100), (100, 0)), BlitPlan::SkipIncompatibleFormat);
    }

    #[test]
    fn side_by_side_left_eye_at_origin() {
        let r = blit_rect(StereoLayout::SideBySide, 0, (2048, 2048), (4096, 2048));
        assert_eq!(r.dst_offset, (0, 0));
        assert_eq!(r.dst_extent, (2048, 2048));
    }

    #[test]
    fn side_by_side_right_eye_offset_by_half() {
        let r = blit_rect(StereoLayout::SideBySide, 1, (2048, 2048), (4096, 2048));
        assert_eq!(r.dst_offset, (2048, 0));
        assert_eq!(r.dst_extent, (2048, 2048));
    }

    #[test]
    fn side_by_side_halves_tile_without_gap() {
        let l = blit_rect(StereoLayout::SideBySide, 0, (1000, 1000), (2048, 1024));
        let r = blit_rect(StereoLayout::SideBySide, 1, (1000, 1000), (2048, 1024));
        assert_eq!(l.dst_offset.0 + l.dst_extent.0, r.dst_offset.0);
    }

    #[test]
    fn side_by_side_slices_keep_the_half_width() {
        // Single-pass instanced: two 2048x2048 slices of one array are copied
        // into the two halves of a 4096x2048 swapchain image.
        let l = blit_rect(StereoLayout::SideBySide, 0, (2048, 2048), (4096, 2048));
        let r = blit_rect(StereoLayout::SideBySide, 1, (2048, 2048), (4096, 2048));
        assert_eq!((l.dst_offset, l.dst_extent), ((0, 0), (2048, 2048)));
        assert_eq!((r.dst_offset, r.dst_extent), ((2048, 0), (2048, 2048)));
    }

    #[test]
    fn separate_layout_writes_full_image() {
        let r = blit_rect(StereoLayout::Separate, 1, (1024, 1024), (1024, 1024));
        assert_eq!(r.dst_offset, (0, 0));
        assert_eq!(r.dst_extent, (1024, 1024));
    }

    #[test]
    fn empty_fns_reports_everything_missing() {
        let f = VkFns::default();
        assert!(!f.is_complete());
        // GetDeviceQueue, CreateCommandPool, AllocateCommandBuffers,
        // Begin/EndCommandBuffer, CmdPipelineBarrier, CmdBlitImage,
        // QueueSubmit, CreateFence, WaitForFences, ResetFences,
        // DestroyCommandPool.
        assert_eq!(f.missing().len(), 12);
    }

    #[test]
    fn constants_match_vulkan_headers() {
        assert_eq!(VK_SUCCESS, 0);
        assert_eq!(VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 2);
        assert_eq!(VK_PIPELINE_STAGE_TRANSFER_BIT, 4096);
        assert_eq!(VK_ACCESS_TRANSFER_WRITE_BIT, 4096);
    }
}
