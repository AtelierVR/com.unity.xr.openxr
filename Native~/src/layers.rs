//! Composition-layer bookkeeping: swapchain registry and layer ordering.
//!
//! Unity drives composition layers from C# (`OpenXRLayerUtility`). The native
//! side only owns a small amount of state:
//!
//! - a `layer id -> swapchain` mapping, created on demand
//! - the ordered list of active layers submitted each frame
//! - default scene layer flags/extensions
//!
//! All of that is pure data manipulation, so it is implemented here (no FFI, no
//! runtime) and covered by tests. `ffi.rs` only marshals into these calls.

use std::collections::BTreeMap;

/// A swapchain created for a layer, as the C# side sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerSwapchain {
    pub layer_id: i32,
    /// Raw `XrSwapchain` handle passed back to C#.
    pub handle: u64,
    /// Render-texture id Unity binds to (0 until the graphics thread assigns).
    pub texture_id: u32,
    pub width: u32,
    pub height: u32,
}

/// Result of a swapchain request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwapchainRequest {
    /// Already created for this layer id.
    Existing(LayerSwapchain),
    /// Caller must create it; the returned spec is what to build.
    Create(SwapchainSpec),
    /// Invalid arguments (negative id, zero size).
    Invalid(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwapchainSpec {
    pub layer_id: i32,
    pub width: u32,
    pub height: u32,
    pub stereo: bool,
}

/// Ordered set of layers submitted for the next frame.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LayerStack {
    /// order -> layer id. `BTreeMap` keeps submission order deterministic.
    active: BTreeMap<i32, i32>,
    pub default_flags: u64,
    pub default_extensions: usize,
}

impl LayerStack {
    /// `ext_composition_layers_AddActiveLayers`: `orders` may be unordered, and
    /// a lower order renders behind a higher one.
    pub fn add(&mut self, layer_ids: &[i32], orders: &[i32]) {
        for (id, order) in layer_ids.iter().zip(orders.iter()) {
            self.active.insert(*order, *id);
        }
    }

    /// `ext_composition_layers_RemoveActiveLayer`.
    pub fn remove(&mut self, order: i32) {
        self.active.remove(&order);
    }

    /// Layer ids in submission order (back to front).
    pub fn ordered(&self) -> Vec<i32> {
        self.active.values().copied().collect()
    }

    pub fn len(&self) -> usize {
        self.active.len()
    }

    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    pub fn clear(&mut self) {
        self.active.clear();
    }

    /// Re-adding the same order replaces the layer (last write wins), which is
    /// what Unity expects when a layer changes type at the same depth.
    pub fn get(&self, order: i32) -> Option<i32> {
        self.active.get(&order).copied()
    }
}

/// Registry of swapchains, one per layer id.
#[derive(Debug, Default)]
pub struct SwapchainRegistry {
    chains: BTreeMap<i32, LayerSwapchain>,
    next_handle: u64,
    next_texture_id: u32,
}

impl SwapchainRegistry {
    pub fn new() -> Self {
        Self {
            chains: BTreeMap::new(),
            // Start at 1: 0 is XR_NULL_HANDLE, which Unity treats as "none".
            next_handle: 1,
            next_texture_id: 1,
        }
    }

    /// Decide whether a swapchain must be created for `layer_id`.
    pub fn request(&self, layer_id: i32, width: u32, height: u32, stereo: bool) -> SwapchainRequest {
        if layer_id < 0 {
            return SwapchainRequest::Invalid("layer id must be >= 0");
        }
        if width == 0 || height == 0 {
            return SwapchainRequest::Invalid("swapchain size must be non-zero");
        }
        if let Some(existing) = self.chains.get(&layer_id) {
            return SwapchainRequest::Existing(*existing);
        }
        SwapchainRequest::Create(SwapchainSpec {
            layer_id,
            width,
            height,
            stereo,
        })
    }

    /// Record a created swapchain. Returns the entry with a fresh handle.
    pub fn register(&mut self, spec: SwapchainSpec) -> LayerSwapchain {
        let handle = self.next_handle;
        self.next_handle += 1;
        let texture_id = self.next_texture_id;
        self.next_texture_id += 1;

        let chain = LayerSwapchain {
            layer_id: spec.layer_id,
            handle,
            texture_id,
            width: spec.width,
            height: spec.height,
        };
        self.chains.insert(spec.layer_id, chain);
        chain
    }

    /// `ext_composition_layers_ReleaseAndDestroySwapchain`.
    pub fn release(&mut self, layer_id: i32) -> bool {
        self.chains.remove(&layer_id).is_some()
    }

    /// `ext_compositor_layers_CreateOrGetRenderTextureId`.
    pub fn texture_id(&self, layer_id: i32) -> Option<u32> {
        self.chains.get(&layer_id).map(|c| c.texture_id)
    }

    pub fn get(&self, layer_id: i32) -> Option<LayerSwapchain> {
        self.chains.get(&layer_id).copied()
    }

    pub fn len(&self) -> usize {
        self.chains.len()
    }

    pub fn is_empty(&self) -> bool {
        self.chains.is_empty()
    }

    /// Drop everything when the session ends.
    pub fn clear(&mut self) {
        self.chains.clear();
    }
}
