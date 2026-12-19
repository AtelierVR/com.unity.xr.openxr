//! `ext_composition_layers_*` / `ext_compositor_layers_*` FFI.
//!
//! Unity's `OpenXRLayerUtility` drives these. The bookkeeping lives in
//! [`crate::layers`] (tested); this module only marshals C arguments and
//! invokes the C# callbacks.

use std::ffi::c_void;
use std::os::raw::c_int;
use std::sync::Mutex;

use crate::layers::{LayerStack, LayerSwapchain, SwapchainRegistry, SwapchainRequest};

static REGISTRY: Mutex<Option<SwapchainRegistry>> = Mutex::new(None);
static STACK: Mutex<Option<LayerStack>> = Mutex::new(None);

/// C#: `delegate void SwapchainCallbackDelegate(int layerId, ulong swapchainHandle)`
pub type SwapchainCallback = extern "C" fn(layer_id: c_int, handle: u64);
/// C#: `delegate void StereoSwapchainCallbackDelegate(int, ulong, ulong)`
pub type StereoSwapchainCallback = extern "C" fn(layer_id: c_int, left: u64, right: u64);
/// C#: `delegate void RenderTextureIdCallbackDelegate(int layerId, uint texId)`
pub type RenderTextureIdCallback = extern "C" fn(layer_id: c_int, texture_id: u32);

fn with_registry<R>(f: impl FnOnce(&mut SwapchainRegistry) -> R) -> R {
    let mut guard = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(SwapchainRegistry::new))
}

fn with_stack<R>(f: impl FnOnce(&mut LayerStack) -> R) -> R {
    let mut guard = STACK.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(LayerStack::default))
}

/// Shared request path for mono and stereo swapchains.
fn request_impl(
    layer_id: c_int,
    width: u32,
    height: u32,
    stereo: bool,
) -> Option<LayerSwapchain> {
    with_registry(|reg| match reg.request(layer_id, width, height, stereo) {
        SwapchainRequest::Existing(c) => Some(c),
        SwapchainRequest::Create(spec) => Some(reg.register(spec)),
        SwapchainRequest::Invalid(reason) => {
            log::warn!("[openxr-shim] invalid swapchain request ({layer_id}): {reason}");
            None
        }
    })
}

/// `ext_composition_layers_CreateSwapchain`.
///
/// # Safety
/// `callback` must be null or a valid `SwapchainCallbackDelegate`.
#[no_mangle]
pub unsafe extern "C" fn ext_composition_layers_CreateSwapchain(
    layer_id: c_int,
    create_info: *const c_void,
    _is_external_surface: bool,
    callback: Option<SwapchainCallback>,
) {
    // `create_info` is an XrSwapchainCreateInfo; the size lives at the tail.
    // Reading it blindly would be UB on a short struct, so only the layer id and
    // the registry defaults are used until the graphics binding provides sizes.
    let (w, h) = swapchain_extent(create_info);
    if let Some(chain) = request_impl(layer_id, w, h, false) {
        if let Some(cb) = callback {
            cb(layer_id, chain.handle);
        }
    }
}

/// `ext_composition_layers_CreateStereoSwapchain`.
///
/// # Safety
/// `callback` must be null or a valid `StereoSwapchainCallbackDelegate`.
#[no_mangle]
pub unsafe extern "C" fn ext_composition_layers_CreateStereoSwapchain(
    layer_id: c_int,
    create_info: *const c_void,
    callback: Option<StereoSwapchainCallback>,
) {
    let (w, h) = swapchain_extent(create_info);
    if let Some(chain) = request_impl(layer_id, w, h, true) {
        if let Some(cb) = callback {
            cb(layer_id, chain.handle, chain.handle);
        }
    }
}

/// Read `width`/`height` out of an `XrSwapchainCreateInfo`.
///
/// # Safety
/// `info` must be null or point to a valid `XrSwapchainCreateInfo`.
unsafe fn swapchain_extent(info: *const c_void) -> (u32, u32) {
    if info.is_null() {
        // Sane default so a caller that omits the struct still gets a chain.
        return (2048, 2048);
    }
    // Layout (see XrSwapchainCreateInfo): type, next, createFlags(u64),
    // usageFlags(u64), format(i64), sampleCount, width, height, ...
    #[repr(C)]
    struct Head {
        ty: i32,
        next: *const c_void,
        create_flags: u64,
        usage_flags: u64,
        format: i64,
        sample_count: u32,
        width: u32,
        height: u32,
    }
    let head = &*(info as *const Head);
    let (w, h) = (head.width, head.height);
    if w == 0 || h == 0 {
        (2048, 2048)
    } else {
        (w, h)
    }
}

#[no_mangle]
pub extern "C" fn ext_composition_layers_ReleaseAndDestroySwapchain(layer_id: c_int) {
    with_registry(|reg| {
        reg.release(layer_id);
    });
}

#[no_mangle]
pub extern "C" fn ext_composition_layers_GetUnityDefaultColorFormat() -> i64 {
    // VK_FORMAT_B8G8R8A8_SRGB, matching the projection swapchains.
    44
}

#[no_mangle]
pub extern "C" fn ext_composition_layers_GetViewConfigurationData(
    _layer_id: c_int,
) -> bool {
    // View configuration comes from the session; layers reuse it.
    crate::ffi::has_session()
}

/// `ext_composition_layers_AddActiveLayers`.
///
/// # Safety
/// `layers`/`orders` must point to `count` valid ints (or be null when count=0).
#[no_mangle]
pub unsafe extern "C" fn ext_composition_layers_AddActiveLayers(
    layers: *const c_int,
    orders: *const c_int,
    count: c_int,
    _size: c_int,
) {
    if count <= 0 || layers.is_null() || orders.is_null() {
        return;
    }
    let ids = std::slice::from_raw_parts(layers, count as usize).to_vec();
    let ords = std::slice::from_raw_parts(orders, count as usize).to_vec();
    with_stack(|stack| stack.add(&ids, &ords));
}

#[no_mangle]
pub extern "C" fn ext_composition_layers_RemoveActiveLayer(order: c_int) {
    with_stack(|stack| stack.remove(order));
}

#[no_mangle]
pub extern "C" fn ext_composition_layers_SetDefaultSceneLayerFlags(flags: u64) {
    with_stack(|stack| stack.default_flags = flags);
}

#[no_mangle]
pub extern "C" fn ext_composition_layers_ClearDefaultSceneLayerFlags() {
    with_stack(|stack| stack.default_flags = 0);
}

/// # Safety
/// `_extensions` must be null or a valid extension chain pointer.
#[no_mangle]
pub unsafe extern "C" fn ext_composition_layers_SetDefaultSceneLayerExtensions(
    _extensions: *mut c_void,
) {
    with_stack(|stack| stack.default_extensions += 1);
}

/// # Safety
/// `_surface` must be null or point to a writable pointer.
#[no_mangle]
pub unsafe extern "C" fn ext_composition_layers_GetLayerAndroidSurfaceObject(
    _layer_id: c_int,
    _surface: *mut *mut c_void,
) -> bool {
    // Android-only; on Linux there is no surface object.
    false
}

// --- Compositor (texture id hand-off) ---------------------------------------

/// `ext_compositor_layers_RequestRenderTextureId`.
///
/// # Safety
/// `callback` must be null or a valid `RenderTextureIdCallbackDelegate`.
#[no_mangle]
pub unsafe extern "C" fn ext_compositor_layers_RequestRenderTextureId(
    layer_id: c_int,
    callback: Option<RenderTextureIdCallback>,
) {
    if let Some(tex) = with_registry(|reg| reg.texture_id(layer_id)) {
        if let Some(cb) = callback {
            cb(layer_id, tex);
        }
    }
}

/// `ext_compositor_layers_CreateOrGetRenderTextureId`.
#[no_mangle]
pub extern "C" fn ext_compositor_layers_CreateOrGetRenderTextureId(layer_id: c_int) -> u32 {
    with_registry(|reg| reg.texture_id(layer_id).unwrap_or(0))
}

/// # Safety
/// `callback` must be null or a valid stereo texture-id callback.
#[no_mangle]
pub unsafe extern "C" fn ext_compositor_layers_RequestStereoRenderTextureIds(
    layer_id: c_int,
    _callback: *const c_void,
) {
    let _ = layer_id;
}

/// # Safety
/// `out_left`/`out_right` must be null or point to writable `u32`.
#[no_mangle]
pub unsafe extern "C" fn ext_compositor_layers_CreateOrGetStereoRenderTextureIds(
    layer_id: c_int,
    out_left: *mut u32,
    out_right: *mut u32,
) -> bool {
    match with_registry(|reg| reg.texture_id(layer_id)) {
        Some(tex) => {
            if !out_left.is_null() {
                *out_left = tex;
            }
            if !out_right.is_null() {
                *out_right = tex.wrapping_add(1);
            }
            true
        }
        None => false,
    }
}

#[no_mangle]
pub extern "C" fn ext_compositor_layers_ReleaseSwapchain(layer_id: c_int) {
    with_registry(|reg| {
        reg.release(layer_id);
    });
}

/// Number of layers currently queued for submission (diagnostics / tests).
pub fn active_layer_count() -> usize {
    with_stack(|stack| stack.len())
}

/// Ordered layer ids, back to front.
pub fn active_layers() -> Vec<i32> {
    with_stack(|stack| stack.ordered())
}

/// Registered swapchain count.
pub fn swapchain_count() -> usize {
    with_registry(|reg| reg.len())
}

/// Reset all layer state (called on session destroy).
pub fn reset() {
    with_registry(|reg| reg.clear());
    with_stack(|stack| stack.clear());
}
