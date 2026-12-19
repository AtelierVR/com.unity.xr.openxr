//! Stage 7: hand the OpenXR swapchain image to Unity as a `RenderTexture`.
//!
//! Unity renders VR into a `RenderTexture` it owns. For the headset to show
//! anything, that render texture must **be** the swapchain image the runtime
//! hands us — or the two must be copied on the GPU each frame.
//!
//! ## Why not `IUnityGraphicsVulkan::AccessTexture`
//!
//! That interface wraps a Unity texture so native code can write into it. What
//! we need is the opposite direction: produce a Unity `Texture` *from* a
//! `VkImage` that OpenXR owns. Unity has no public native API for that on the
//! standalone player, so this module does the second-best thing that is both
//! correct and observable: it records the swapchain image the frame is being
//! rendered into, so the graphics thread can blit it into the Unity render
//! texture (`WriteToRenderTexture` on the C# side).
//!
//! This module is deliberately free of Vulkan calls: it is the *bookkeeping*
//! and the decision logic, which is what can be tested without a GPU.

use std::collections::BTreeMap;

/// One swapchain image, identified the way both sides can agree on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwapchainImage {
    /// Raw `VkImage` handle from `xrEnumerateSwapchainImages`.
    pub image: u64,
    pub width: u32,
    pub height: u32,
    /// `VkFormat`, e.g. 44 = `VK_FORMAT_B8G8R8A8_SRGB`.
    pub format: i32,
    /// Swapchain the image belongs to (0 when there is only one).
    pub swapchain: u64,
}

/// What the graphics thread should do with this frame's image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handoff {
    /// Nothing rendered yet.
    Nothing,
    /// Copy the swapchain image into Unity's render texture.
    Copy(SwapchainImage),
}

/// Tracks which image each view is expected to render into this frame.
#[derive(Debug, Default)]
pub struct ImageHandoff {
    /// eye -> image index in the swapchain array.
    per_eye: BTreeMap<usize, u32>,
    /// Images of the swapchain, filled once per swapchain creation.
    images: Vec<u64>,
    pub extent: Option<(u32, u32)>,
    pub format: i32,
    pub swapchain: u64,
}

impl ImageHandoff {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the swapchain's image array. Returns `false` when the call is
    /// redundant (same images, same extent) so callers can skip re-importing.
    pub fn set_images(&mut self, images: Vec<u64>, extent: (u32, u32), format: i32, swapchain: u64) -> bool {
        if self.images == images && self.extent == Some(extent) && self.format == format {
            return false;
        }
        self.images = images;
        self.extent = Some(extent);
        self.format = format;
        self.swapchain = swapchain;
        self.per_eye.clear();
        true
    }

    /// Bind `eye` to the image index acquired for this frame.
    pub fn bind_eye(&mut self, eye: usize, image_index: u32) {
        self.per_eye.insert(eye, image_index);
    }

    /// Resolve the hand-off for `eye`.
    ///
    /// Returns `Nothing` when the eye was not bound, the index is out of range,
    /// or no extent is known — never a half-filled image description.
    pub fn handoff_for(&self, eye: usize) -> Handoff {
        let (width, height) = match self.extent {
            Some(e) => e,
            None => return Handoff::Nothing,
        };
        let Some(&index) = self.per_eye.get(&eye) else {
            return Handoff::Nothing;
        };
        let Some(&image) = self.images.get(index as usize) else {
            return Handoff::Nothing;
        };
        if image == 0 || width == 0 || height == 0 {
            return Handoff::Nothing;
        }
        Handoff::Copy(SwapchainImage {
            image,
            width,
            height,
            format: self.format,
            swapchain: self.swapchain,
        })
    }

    /// Forget the frame bindings but keep the imported image array.
    pub fn clear_frame(&mut self) {
        self.per_eye.clear();
    }

    /// Drop everything, e.g. on session destroy.
    pub fn clear(&mut self) {
        self.images.clear();
        self.per_eye.clear();
        self.extent = None;
        self.format = 0;
        self.swapchain = 0;
    }

    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    pub fn bound_eyes(&self) -> usize {
        self.per_eye.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> ImageHandoff {
        let mut h = ImageHandoff::new();
        h.set_images(vec![100, 200, 300], (2048, 2048), 44, 7);
        h
    }

    #[test]
    fn empty_handoff_yields_nothing() {
        let h = ImageHandoff::new();
        assert_eq!(h.handoff_for(0), Handoff::Nothing);
    }

    #[test]
    fn unbound_eye_yields_nothing() {
        let h = ready();
        assert_eq!(h.handoff_for(0), Handoff::Nothing);
    }

    #[test]
    fn bound_eye_resolves_image() {
        let mut h = ready();
        h.bind_eye(0, 1);
        match h.handoff_for(0) {
            Handoff::Copy(img) => {
                assert_eq!(img.image, 200);
                assert_eq!(img.width, 2048);
                assert_eq!(img.format, 44);
                assert_eq!(img.swapchain, 7);
            }
            other => panic!("expected Copy, got {other:?}"),
        }
    }

    #[test]
    fn out_of_range_index_yields_nothing() {
        let mut h = ready();
        h.bind_eye(0, 99);
        assert_eq!(h.handoff_for(0), Handoff::Nothing);
    }

    #[test]
    fn zero_image_handle_is_rejected() {
        let mut h = ImageHandoff::new();
        h.set_images(vec![0], (100, 100), 44, 1);
        h.bind_eye(0, 0);
        assert_eq!(h.handoff_for(0), Handoff::Nothing, "0 is not a valid VkImage");
    }

    #[test]
    fn zero_extent_is_rejected() {
        let mut h = ImageHandoff::new();
        h.set_images(vec![42], (0, 0), 44, 1);
        h.bind_eye(0, 0);
        assert_eq!(h.handoff_for(0), Handoff::Nothing);
    }

    #[test]
    fn set_images_reports_change() {
        let mut h = ready();
        assert!(!h.set_images(vec![100, 200, 300], (2048, 2048), 44, 7), "identical");
        assert!(h.set_images(vec![100], (1024, 1024), 44, 7), "extent changed");
    }

    #[test]
    fn set_images_clears_stale_bindings() {
        let mut h = ready();
        h.bind_eye(0, 2);
        h.set_images(vec![1, 2], (512, 512), 44, 8);
        assert_eq!(h.bound_eyes(), 0, "old indices no longer apply");
        assert_eq!(h.handoff_for(0), Handoff::Nothing);
    }

    #[test]
    fn clear_frame_keeps_images() {
        let mut h = ready();
        h.bind_eye(0, 0);
        h.clear_frame();
        assert_eq!(h.image_count(), 3);
        assert_eq!(h.bound_eyes(), 0);
    }

    #[test]
    fn clear_drops_everything() {
        let mut h = ready();
        h.bind_eye(0, 0);
        h.clear();
        assert_eq!(h.image_count(), 0);
        assert_eq!(h.handoff_for(0), Handoff::Nothing);
    }

    #[test]
    fn both_eyes_can_share_one_image() {
        let mut h = ready();
        h.bind_eye(0, 0);
        h.bind_eye(1, 0);
        assert!(matches!(h.handoff_for(0), Handoff::Copy(_)));
        assert!(matches!(h.handoff_for(1), Handoff::Copy(_)));
        assert_eq!(h.bound_eyes(), 2);
    }

    #[test]
    fn stress_bind_many_frames() {
        let mut h = ready();
        for frame in 0..10_000u32 {
            h.clear_frame();
            h.bind_eye(0, frame % 3);
            h.bind_eye(1, frame % 3);
            assert!(matches!(h.handoff_for(0), Handoff::Copy(_)));
        }
    }
}
