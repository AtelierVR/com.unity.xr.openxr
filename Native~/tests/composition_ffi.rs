//! Stress the composition-layer FFI surface through raw pointers, exactly as
//! Unity's `OpenXRLayerUtility` calls it.

use std::ffi::c_void;
use std::os::raw::c_int;
use std::sync::atomic::{AtomicUsize, Ordering};

use UnityOpenXR::composition::{
    active_layer_count, active_layers, ext_compositor_layers_CreateOrGetRenderTextureId,
    ext_compositor_layers_CreateOrGetStereoRenderTextureIds,
    ext_compositor_layers_ReleaseSwapchain, ext_compositor_layers_RequestRenderTextureId,
    ext_composition_layers_AddActiveLayers, ext_composition_layers_ClearDefaultSceneLayerFlags,
    ext_composition_layers_CreateStereoSwapchain, ext_composition_layers_CreateSwapchain,
    ext_composition_layers_GetLayerAndroidSurfaceObject,
    ext_composition_layers_GetUnityDefaultColorFormat,
    ext_composition_layers_ReleaseAndDestroySwapchain,
    ext_composition_layers_RemoveActiveLayer, ext_composition_layers_SetDefaultSceneLayerFlags,
    ext_composition_layers_SetDefaultSceneLayerExtensions, reset, swapchain_count,
};

/// `XrSwapchainCreateInfo` head, matching the plugin layout.
#[repr(C)]
struct CreateInfo {
    ty: i32,
    next: *const c_void,
    create_flags: u64,
    usage_flags: u64,
    format: i64,
    sample_count: u32,
    width: u32,
    height: u32,
}

fn info(w: u32, h: u32) -> CreateInfo {
    CreateInfo {
        ty: 1000000004,
        next: std::ptr::null(),
        create_flags: 0,
        usage_flags: 0,
        format: 44,
        sample_count: 1,
        width: w,
        height: h,
    }
}

static CALLS: AtomicUsize = AtomicUsize::new(0);
static LAST_ID: AtomicUsize = AtomicUsize::new(0);
static LAST_HANDLE: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_swapchain(layer_id: c_int, handle: u64) {
    CALLS.fetch_add(1, Ordering::SeqCst);
    LAST_ID.store(layer_id as usize, Ordering::SeqCst);
    LAST_HANDLE.store(handle as usize, Ordering::SeqCst);
}

extern "C" fn on_stereo(layer_id: c_int, left: u64, _right: u64) {
    CALLS.fetch_add(1, Ordering::SeqCst);
    LAST_ID.store(layer_id as usize, Ordering::SeqCst);
    LAST_HANDLE.store(left as usize, Ordering::SeqCst);
}

extern "C" fn on_texture(layer_id: c_int, tex: u32) {
    CALLS.fetch_add(1, Ordering::SeqCst);
    LAST_ID.store(layer_id as usize, Ordering::SeqCst);
    LAST_HANDLE.store(tex as usize, Ordering::SeqCst);
}

/// The composition layer state is process-global, so tests are serialized.
static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn guard() -> std::sync::MutexGuard<'static, ()> {
    let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset();
    CALLS.store(0, Ordering::SeqCst);
    g
}

#[test]
fn create_swapchain_invokes_callback() {
    let _g = guard();
    let ci = info(1024, 1024);
    unsafe {
        ext_composition_layers_CreateSwapchain(
            4,
            &ci as *const _ as *const c_void,
            false,
            Some(on_swapchain),
        );
    }
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(LAST_ID.load(Ordering::SeqCst), 4);
    assert_ne!(LAST_HANDLE.load(Ordering::SeqCst), 0);
    assert_eq!(swapchain_count(), 1);
}

#[test]
fn create_swapchain_is_cached_per_layer() {
    let _g = guard();
    let ci = info(64, 64);
    unsafe {
        ext_composition_layers_CreateSwapchain(
            2,
            &ci as *const _ as *const c_void,
            false,
            Some(on_swapchain),
        );
    }
    let first = LAST_HANDLE.load(Ordering::SeqCst);
    unsafe {
        ext_composition_layers_CreateSwapchain(
            2,
            &ci as *const _ as *const c_void,
            false,
            Some(on_swapchain),
        );
    }
    assert_eq!(LAST_HANDLE.load(Ordering::SeqCst), first, "handle must be stable");
    assert_eq!(swapchain_count(), 1);
}

#[test]
fn create_swapchain_null_callback_is_safe() {
    let _g = guard();
    let ci = info(8, 8);
    unsafe {
        ext_composition_layers_CreateSwapchain(
            1,
            &ci as *const _ as *const c_void,
            false,
            None,
        );
    }
    assert_eq!(swapchain_count(), 1);
}

#[test]
fn create_swapchain_null_info_uses_default_size() {
    let _g = guard();
    unsafe {
        ext_composition_layers_CreateSwapchain(5, std::ptr::null(), false, Some(on_swapchain));
    }
    assert_eq!(swapchain_count(), 1);
    assert_ne!(LAST_HANDLE.load(Ordering::SeqCst), 0);
}

#[test]
fn create_swapchain_zero_size_falls_back() {
    let _g = guard();
    let ci = info(0, 0);
    unsafe {
        ext_composition_layers_CreateSwapchain(
            6,
            &ci as *const _ as *const c_void,
            false,
            Some(on_swapchain),
        );
    }
    assert_eq!(swapchain_count(), 1, "zero size must not create a broken chain");
}

#[test]
fn create_swapchain_negative_layer_rejected() {
    let _g = guard();
    let ci = info(16, 16);
    unsafe {
        ext_composition_layers_CreateSwapchain(
            -3,
            &ci as *const _ as *const c_void,
            false,
            Some(on_swapchain),
        );
    }
    assert_eq!(CALLS.load(Ordering::SeqCst), 0, "no callback on invalid input");
    assert_eq!(swapchain_count(), 0);
}

#[test]
fn stereo_swapchain_reports_two_handles() {
    let _g = guard();
    let ci = info(2048, 2048);
    unsafe {
        ext_composition_layers_CreateStereoSwapchain(
            7,
            &ci as *const _ as *const c_void,
            Some(on_stereo),
        );
    }
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    assert_ne!(LAST_HANDLE.load(Ordering::SeqCst), 0);
}

#[test]
fn release_destroys_swapchain() {
    let _g = guard();
    let ci = info(32, 32);
    unsafe {
        ext_composition_layers_CreateSwapchain(
            8,
            &ci as *const _ as *const c_void,
            false,
            None,
        );
    }
    assert_eq!(swapchain_count(), 1);
    ext_composition_layers_ReleaseAndDestroySwapchain(8);
    assert_eq!(swapchain_count(), 0);
    // Idempotent.
    ext_composition_layers_ReleaseAndDestroySwapchain(8);
    ext_compositor_layers_ReleaseSwapchain(8);
    assert_eq!(swapchain_count(), 0);
}

#[test]
fn texture_id_roundtrip() {
    let _g = guard();
    let ci = info(128, 128);
    unsafe {
        ext_composition_layers_CreateSwapchain(
            3,
            &ci as *const _ as *const c_void,
            false,
            None,
        );
    }
    let tex = ext_compositor_layers_CreateOrGetRenderTextureId(3);
    assert_ne!(tex, 0);
    assert_eq!(ext_compositor_layers_CreateOrGetRenderTextureId(3), tex);
    assert_eq!(ext_compositor_layers_CreateOrGetRenderTextureId(999), 0);

    unsafe { ext_compositor_layers_RequestRenderTextureId(3, Some(on_texture)) };
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(LAST_HANDLE.load(Ordering::SeqCst), tex as usize);
}

#[test]
fn stereo_texture_ids_differ() {
    let _g = guard();
    let ci = info(256, 256);
    unsafe {
        ext_composition_layers_CreateStereoSwapchain(
            12,
            &ci as *const _ as *const c_void,
            None,
        );
    }
    let (mut l, mut r) = (0u32, 0u32);
    let ok = unsafe {
        ext_compositor_layers_CreateOrGetStereoRenderTextureIds(12, &mut l, &mut r)
    };
    assert!(ok);
    assert_ne!(l, 0);
    assert_ne!(l, r);
}

#[test]
fn stereo_texture_ids_missing_layer_returns_false() {
    let _g = guard();
    let (mut l, mut r) = (7u32, 7u32);
    let ok = unsafe {
        ext_compositor_layers_CreateOrGetStereoRenderTextureIds(404, &mut l, &mut r)
    };
    assert!(!ok);
    assert_eq!((l, r), (7, 7), "out params must be untouched on failure");
}

#[test]
fn stereo_texture_ids_null_out_is_safe() {
    let _g = guard();
    let ci = info(16, 16);
    unsafe {
        ext_composition_layers_CreateStereoSwapchain(
            13,
            &ci as *const _ as *const c_void,
            None,
        );
    }
    assert!(unsafe {
        ext_compositor_layers_CreateOrGetStereoRenderTextureIds(
            13,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    });
}

#[test]
fn add_and_remove_active_layers() {
    let _g = guard();
    let ids: [c_int; 3] = [10, 11, 12];
    let orders: [c_int; 3] = [2, 0, 1];
    unsafe {
        ext_composition_layers_AddActiveLayers(
            ids.as_ptr(),
            orders.as_ptr(),
            3,
            std::mem::size_of::<c_int>() as c_int,
        );
    }
    assert_eq!(active_layer_count(), 3);
    assert_eq!(active_layers(), vec![11, 12, 10]);

    ext_composition_layers_RemoveActiveLayer(0);
    assert_eq!(active_layers(), vec![12, 10]);
    // Removing a missing order is a no-op.
    ext_composition_layers_RemoveActiveLayer(42);
    assert_eq!(active_layer_count(), 2);
}

#[test]
fn add_active_layers_null_is_safe() {
    let _g = guard();
    unsafe {
        ext_composition_layers_AddActiveLayers(std::ptr::null(), std::ptr::null(), 5, 4);
        ext_composition_layers_AddActiveLayers(std::ptr::null(), std::ptr::null(), 0, 4);
    }
    assert_eq!(active_layer_count(), 0);
}

#[test]
fn add_active_layers_zero_count_is_noop() {
    let _g = guard();
    let ids: [c_int; 1] = [1];
    let orders: [c_int; 1] = [0];
    unsafe {
        ext_composition_layers_AddActiveLayers(ids.as_ptr(), orders.as_ptr(), 0, 4);
    }
    assert_eq!(active_layer_count(), 0);
}

#[test]
fn default_flags_set_and_clear() {
    let _g = guard();
    ext_composition_layers_SetDefaultSceneLayerFlags(0x7);
    ext_composition_layers_ClearDefaultSceneLayerFlags();
    // No panic, no state leak between tests thanks to `reset()`.
    unsafe { ext_composition_layers_SetDefaultSceneLayerExtensions(std::ptr::null_mut()) };
}

#[test]
fn color_format_matches_vulkan_bgra_srgb() {
    let _g = guard();
    assert_eq!(ext_composition_layers_GetUnityDefaultColorFormat(), 44);
}

#[test]
fn android_surface_object_absent_on_linux() {
    let _g = guard();
    let mut surface: *mut c_void = std::ptr::dangling_mut();
    let found = unsafe { ext_composition_layers_GetLayerAndroidSurfaceObject(1, &mut surface) };
    assert!(!found);
}

#[test]
fn stress_1000_layers_create_and_release() {
    let _g = guard();
    let ci = info(64, 64);
    for id in 0..1000 {
        unsafe {
            ext_composition_layers_CreateSwapchain(
                id,
                &ci as *const _ as *const c_void,
                false,
                None,
            );
        }
    }
    assert_eq!(swapchain_count(), 1000);
    for id in 0..1000 {
        ext_composition_layers_ReleaseAndDestroySwapchain(id);
    }
    assert_eq!(swapchain_count(), 0);
}

#[test]
fn stress_interleaved_layer_updates() {
    let _g = guard();
    let ids: Vec<c_int> = (0..100).collect();
    let orders: Vec<c_int> = (0..100).rev().collect();
    unsafe {
        ext_composition_layers_AddActiveLayers(
            ids.as_ptr(),
            orders.as_ptr(),
            100,
            4,
        );
    }
    assert_eq!(active_layer_count(), 100);
    // Order is what matters, not insertion order: id N got order 99-N, so the
    // lowest order (id 99) is drawn first.
    assert_eq!(active_layers().first(), Some(&99));
    assert_eq!(active_layers().last(), Some(&0));
    for order in 0..100 {
        ext_composition_layers_RemoveActiveLayer(order);
    }
    assert_eq!(active_layer_count(), 0);
}
