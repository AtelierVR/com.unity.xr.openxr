//! Hand-off of Unity's rendered eye textures to the live frame loop.
//!
//! The graphics-thread `SubmitCurrentFrame` callback resolves Unity's eye
//! textures to Vulkan images and publishes them here; `live::end_frame` reads
//! them when blitting into the OpenXR swapchains.
//!
//! Kept tiny and deterministic so it can be unit-tested without a GPU.

use std::sync::Mutex;

/// One eye's source image for the frame about to be submitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EyeImage {
    /// Raw `VkImage` (opaque u64 so this module stays FFI-free).
    pub image: u64,
    /// `VkFormat` of the source image.
    pub format: i32,
    /// Current `VkImageLayout`, so the blit barrier matches reality.
    pub layout: i32,
    pub width: u32,
    pub height: u32,
    /// Array layer the eye was rendered into. `0` for a plain 2D texture; in
    /// single-pass instanced mode both eyes share one texture array, so the
    /// left eye is layer 0 and the right eye layer 1.
    pub slice: u32,
}

static SOURCES: Mutex<[Option<EyeImage>; 2]> = Mutex::new([None, None]);

fn lock() -> std::sync::MutexGuard<'static, [Option<EyeImage>; 2]> {
    SOURCES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Publish the image Unity rendered `eye` into this frame.
pub fn set_eye(eye: usize, image: EyeImage) {
    if let Some(slot) = lock().get_mut(eye) {
        *slot = Some(image);
    }
}

/// Image for `eye`, if it was published this frame.
pub fn eye(eye: usize) -> Option<EyeImage> {
    lock().get(eye).copied().flatten()
}

/// Forget both eyes (called when a frame is finished or on teardown).
pub fn clear() {
    *lock() = [None, None];
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(v: u64) -> EyeImage {
        EyeImage {
            image: v,
            format: 44,
            layout: 5,
            width: 16,
            height: 16,
            slice: 0,
        }
    }

    #[test]
    fn round_trip_per_eye() {
        clear();
        set_eye(0, img(1));
        set_eye(1, img(2));
        assert_eq!(eye(0), Some(img(1)));
        assert_eq!(eye(1), Some(img(2)));
        clear();
        assert_eq!(eye(0), None);
    }

    #[test]
    fn out_of_range_is_ignored() {
        clear();
        set_eye(9, img(3));
        assert_eq!(eye(0), None);
        assert_eq!(eye(9), None);
    }
}
