//! `Display_CreateTexture` / `Display_DestroyTexture` — Unity's VR texture
//! allocation path, reverse-engineered from the real `libUnityOpenXR.so`
//! (Android arm64, the only architecture Unity ships).
//!
//! ## How Unity actually presents VR
//!
//! Unity does **not** read the OpenXR swapchain image. It does the opposite:
//!
//! 1. Unity renders into its own VR textures, then asks the plugin to wrap
//!    them so the runtime can display them.
//! 2. The plugin passes the `VkImage` back through
//!    `UnityXRRenderTextureDesc.color.nativePtr`, or passes
//!    `kUnityXRRenderTextureIdDontCare` and lets Unity allocate.
//! 3. The plugin resolves the winning image with
//!    `UnityVulkanGenericGraphicsPlugin::GetNativeTexturePtr`, then builds the
//!    projection layer sub-image from **that** `VkImage`.
//!
//! So the correct implementation is to keep a registry of Unity-owned textures
//! keyed by id, and use the id handed to us in
//! `UnityXRRenderTextureDesc` when composing the layer.
//!
//! The struct layouts below mirror `Runtime/OpenXRUnityAPI.cs` exactly.

use std::collections::BTreeMap;

/// `UnityXRRenderTextureID`
pub type RenderTextureId = u32;

/// `kUnityXRRenderTextureIdDontCare`: let Unity allocate the backing image.
pub const TEXTURE_ID_DONT_CARE: RenderTextureId = 0;

/// `UnityXRTextureData`
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UnityXRTextureData {
    /// Vulkan: `VkImage*`. `TEXTURE_ID_DONT_CARE` (null) lets Unity allocate.
    pub native_ptr: *mut std::ffi::c_void,
    /// Texture id to share color/depth with when the format is "reference".
    pub reference_texture_id: RenderTextureId,
}

// SAFETY: the pointer is an opaque GPU handle Unity owns; the id is a plain int.
unsafe impl Send for UnityXRTextureData {}

/// `UnityXRRenderTextureDesc`
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct UnityXRRenderTextureDesc {
    /// `UnityXRRenderTextureFormat`
    pub color_format: i32,
    pub color: UnityXRTextureData,
    /// `UnityXRDepthTextureFormat`
    pub depth_format: i32,
    pub depth: UnityXRTextureData,
    /// `UnityXRShadingRateFormat`
    pub shading_rate_format: i32,
    pub shading_rate: UnityXRTextureData,
    pub width: u32,
    pub height: u32,
    pub texture_array_length: u32,
    /// Combination of `UnityXRRenderTextureFlags`.
    pub flags: u32,
}

/// Flags we care about (`UnityXRRenderTextureFlags`).
pub mod flags {
    pub const UV_TOP_TO_BOTTOM: u32 = 1 << 0;
    pub const MULTISAMPLE_AUTO_RESOLVE: u32 = 1 << 1;
    pub const LOCKED_WIDTH_HEIGHT: u32 = 1 << 2;
    pub const WRITE_ONLY: u32 = 1 << 3;
    pub const SRGB: u32 = 1 << 4;
}

/// What the registry knows about one allocated texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureEntry {
    pub id: RenderTextureId,
    pub width: u32,
    pub height: u32,
    pub color_format: i32,
    pub depth_format: i32,
    pub array_length: u32,
    pub flags: u32,
    /// `VkImage` Unity gave us (or that we allocated), 0 when Unity owns it.
    pub image: u64,
    /// True when Unity allocated the image and only we hold the id.
    pub unity_owned: bool,
}

/// Registry of textures Unity created through `Display_CreateTexture`.
#[derive(Debug, Default)]
pub struct TextureRegistry {
    entries: BTreeMap<RenderTextureId, TextureEntry>,
    next_id: RenderTextureId,
}

impl TextureRegistry {
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            // 0 is kUnityXRRenderTextureIdDontCare, so ids start at 1.
            next_id: 1,
        }
    }

    /// Validate a descriptor before allocating anything.
    ///
    /// Mirrors Unity's own rejections: a zero-sized texture cannot be a render
    /// target, and a texture array of length 0 is meaningless (1 is implicit).
    pub fn validate(desc: &UnityXRRenderTextureDesc) -> Result<(), &'static str> {
        if desc.width == 0 || desc.height == 0 {
            return Err("texture size must be non-zero");
        }
        if desc.color_format < 0 || desc.depth_format < 0 || desc.shading_rate_format < 0 {
            return Err("unknown texture format");
        }
        Ok(())
    }

    /// Register a texture. Returns the id Unity will use from now on.
    pub fn create(&mut self, desc: &UnityXRRenderTextureDesc) -> Result<TextureEntry, &'static str> {
        Self::validate(desc)?;

        let id = self.next_id;
        self.next_id += 1;

        let entry = TextureEntry {
            id,
            width: desc.width,
            height: desc.height,
            color_format: desc.color_format,
            depth_format: desc.depth_format,
            array_length: desc.texture_array_length.max(1),
            flags: desc.flags,
            image: desc.color.native_ptr as u64,
            // Unity owns the image when it did not hand us one.
            unity_owned: desc.color.native_ptr.is_null(),
        };
        self.entries.insert(id, entry);
        Ok(entry)
    }

    /// `Display_DestroyTexture`. Returns false for an unknown id.
    pub fn destroy(&mut self, id: RenderTextureId) -> bool {
        self.entries.remove(&id).is_some()
    }

    pub fn get(&self, id: RenderTextureId) -> Option<TextureEntry> {
        self.entries.get(&id).copied()
    }

    /// True when the descriptor asks for an sRGB swapchain format.
    pub fn wants_srgb(desc: &UnityXRRenderTextureDesc) -> bool {
        desc.flags & flags::SRGB != 0
    }

    /// True when Unity renders straight into the runtime image (no blit).
    pub fn is_direct(desc: &UnityXRRenderTextureDesc) -> bool {
        !desc.color.native_ptr.is_null()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Lowest-id live texture, i.e. the main VR render target.
    ///
    /// Unity creates several (color, motion vectors, depth); the first one it
    /// allocates is the color target the camera renders into.
    pub fn first(&self) -> Option<TextureEntry> {
        self.entries.values().next().copied()
    }
}

/// Description of a Unity texture, in the form the blit engine needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlitSource {
    /// `VkImage` Unity allocated.
    pub image: u64,
    pub width: u32,
    pub height: u32,
    /// `VkFormat` when known, 0 when Unity only gave us its own enum.
    pub format: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(width: u32, height: u32) -> UnityXRRenderTextureDesc {
        UnityXRRenderTextureDesc {
            color_format: 1,
            color: UnityXRTextureData::default(),
            depth_format: 1,
            depth: UnityXRTextureData::default(),
            shading_rate_format: 0,
            shading_rate: UnityXRTextureData::default(),
            width,
            height,
            texture_array_length: 1,
            flags: flags::SRGB,
        }
    }

    #[test]
    fn desc_layout_matches_csharp() {
        // Verified against the C# marshalling layout:
        //   colorFormat    i32   @ 0   (+4 pad: pointer needs 8-byte alignment)
        //   color          16    @ 8
        //   depthFormat    i32   @ 24  (+4 pad)
        //   depth          16    @ 32
        //   shadingRateFmt i32   @ 48  (+4 pad)
        //   shadingRate    16    @ 56
        //   width/height/arrayLength/flags = 4 u32 @ 72..88
        let size = std::mem::size_of::<UnityXRRenderTextureDesc>();
        assert_eq!(size, 88, "layout must match the C# struct Unity marshals");

        let d = desc(1, 1);
        let base = &d as *const _ as usize;
        assert_eq!(&d.color as *const _ as usize - base, 8, "color offset");
        assert_eq!(&d.depth as *const _ as usize - base, 32, "depth offset");
        assert_eq!(&d.shading_rate as *const _ as usize - base, 56, "shading offset");
        assert_eq!(&d.width as *const _ as usize - base, 72, "width offset");
        assert_eq!(&d.flags as *const _ as usize - base, 84, "flags offset");
    }

    #[test]
    fn texture_data_layout() {
        assert_eq!(std::mem::size_of::<UnityXRTextureData>(), 16);
    }

    #[test]
    fn ids_never_collide_with_dont_care() {
        let mut reg = TextureRegistry::new();
        for _ in 0..500 {
            let e = reg.create(&desc(1024, 1024)).unwrap();
            assert_ne!(e.id, TEXTURE_ID_DONT_CARE);
        }
        assert_eq!(reg.len(), 500);
    }

    #[test]
    fn rejects_zero_size() {
        let mut reg = TextureRegistry::new();
        assert!(reg.create(&desc(0, 100)).is_err());
        assert!(reg.create(&desc(100, 0)).is_err());
        assert!(reg.is_empty());
    }

    #[test]
    fn rejects_negative_format() {
        let mut reg = TextureRegistry::new();
        let mut d = desc(64, 64);
        d.color_format = -1;
        assert!(reg.create(&d).is_err());
    }

    #[test]
    fn null_ptr_means_unity_owns_the_image() {
        let mut reg = TextureRegistry::new();
        let e = reg.create(&desc(2048, 2048)).unwrap();
        assert!(e.unity_owned);
        assert_eq!(e.image, 0);
    }

    #[test]
    fn provided_ptr_is_kept() {
        let mut reg = TextureRegistry::new();
        let mut d = desc(1024, 1024);
        d.color.native_ptr = 0xABCD as *mut _;
        let e = reg.create(&d).unwrap();
        assert!(!e.unity_owned);
        assert_eq!(e.image, 0xABCD);
    }

    #[test]
    fn zero_array_length_becomes_one() {
        let mut reg = TextureRegistry::new();
        let mut d = desc(64, 64);
        d.texture_array_length = 0;
        assert_eq!(reg.create(&d).unwrap().array_length, 1);
    }

    #[test]
    fn destroy_unknown_returns_false() {
        let mut reg = TextureRegistry::new();
        assert!(!reg.destroy(42));
    }

    #[test]
    fn destroy_then_reuse_gets_new_id() {
        let mut reg = TextureRegistry::new();
        let first = reg.create(&desc(64, 64)).unwrap();
        assert!(reg.destroy(first.id));
        let second = reg.create(&desc(64, 64)).unwrap();
        assert!(second.id > first.id);
    }

    #[test]
    fn srgb_flag_detected() {
        let d = desc(64, 64);
        assert!(TextureRegistry::wants_srgb(&d));
        let mut plain = desc(64, 64);
        plain.flags = 0;
        assert!(!TextureRegistry::wants_srgb(&plain));
    }

    #[test]
    fn first_returns_lowest_id() {
        let mut reg = TextureRegistry::new();
        let a = reg.create(&desc(16, 16)).unwrap();
        reg.create(&desc(32, 32)).unwrap();
        assert_eq!(reg.first().unwrap().id, a.id);
    }

    #[test]
    fn first_is_none_when_empty() {
        let reg = TextureRegistry::new();
        assert!(reg.first().is_none());
    }

    #[test]
    fn first_skips_destroyed() {
        let mut reg = TextureRegistry::new();
        let a = reg.create(&desc(16, 16)).unwrap();
        let b = reg.create(&desc(32, 32)).unwrap();
        reg.destroy(a.id);
        assert_eq!(reg.first().unwrap().id, b.id);
    }

    #[test]
    fn stress_create_destroy_10k() {
        let mut reg = TextureRegistry::new();
        for _ in 0..10_000 {
            let e = reg.create(&desc(32, 32)).unwrap();
            assert!(reg.destroy(e.id));
        }
        assert!(reg.is_empty());
    }
}
