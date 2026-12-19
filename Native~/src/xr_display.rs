//! `IUnityXRDisplayInterface::RegisterDisplayProvider` — the call that lets
//! Unity's XRDisplay subsystem come up at all.
//!
//! ## Why Unity needs this
//!
//! `XRDisplaySubsystem.Initialize` fails with `error: 1` unless the plugin
//! registered a display provider during `UnityPluginLoad`. That is what pushed
//! XR Management to fall back to OpenVR.
//!
//! ## Contract, recovered from `libXRSDKOpenVR.so`
//!
//! `RegisterDisplayLifecycleProvider` there builds this struct on the stack
//! (exactly 40 bytes zeroed, then filled) and calls vtable slot 0 with
//! `(pluginName, displayId, &provider)`:
//!
//! ```text
//! +0x00  void* context
//! +0x08  void (*Initialize)(void* context, void* display)
//! +0x10  void (*Start)     (void* context, void* display)
//! +0x18  void (*Stop)      (void* context, void* display)
//! +0x20  void (*Shutdown)  (void* context, void* display)
//! ```
//!
//! The OpenVR thunks take `(rdi, rsi)` and forward them swapped, so the second
//! parameter is Unity's `UnityXRDisplay*` handle, not our context.

use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

use crate::unity_vulkan::{fetch_interface, UnityInterfaceGuid};
use crate::xr_sdk::{GUID_XR_DISPLAY, GUID_XR_INPUT};

/// `kUnitySubsystemErrorCodeSuccess`
pub const SUBSYSTEM_SUCCESS: i32 = 0;

/// Provider name Unity matches when it creates the display subsystem.
///
/// This is **not** the DllImport name ("UnityOpenXR"): Unity's own OpenXR
/// plugin registers as `"OpenXR XR Plugin"`, read straight from
/// `Load_Display` in `libUnityOpenXR.so`
/// (`RegisterLifecycleProvider("OpenXR XR Plugin", "OpenXR Display", &provider)`).
/// Registering under any other name makes Unity answer
/// `kUnitySubsystemErrorCodeFailure` with "failed to find any matching
/// lifecycle providers".
pub const PLUGIN_NAME: &str = "OpenXR XR Plugin";

/// Must equal the `displays[].id` in `UnitySubsystemsManifest.json`.
pub const DISPLAY_ID: &str = "OpenXR Display";

/// Unity's `UnityXRDisplay*` handle, valid during a session.
static DISPLAY_HANDLE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Why registration failed, if it did (read by diagnostics).
static REGISTER_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// `UnityLifecycleProvider` (40 bytes).
///
/// Unity calls every callback as `(UnitySubsystemHandle display, void* userData)`.
/// `Initialize`/`Start` return `UnitySubsystemErrorCode` (0 = success).
#[repr(C)]
pub struct DisplayProvider {
    pub user_data: *mut c_void,
    pub initialize: Option<extern "C" fn(*mut c_void, *mut c_void) -> i32>,
    pub start: Option<extern "C" fn(*mut c_void, *mut c_void) -> i32>,
    pub stop: Option<extern "C" fn(*mut c_void, *mut c_void)>,
    pub shutdown: Option<extern "C" fn(*mut c_void, *mut c_void)>,
}

// SAFETY: the struct only holds plain pointers Unity provided.
unsafe impl Sync for DisplayProvider {}

/// Slot 0 of `IUnityXRDisplayInterface`.
///
/// Three arguments and **no `this`**: `libXRSDKOpenVR.so` builds the call as
/// `rdi = "XRSDKOpenVR"`, `rsi = "OpenVR Display"`, `rdx = &provider`, then
/// `call *slot0` (0x346db in `RegisterDisplayLifecycleProvider`).
type RegisterDisplayProviderFn = unsafe extern "C" fn(
    plugin_name: *const c_char,
    display_id: *const c_char,
    provider: *const DisplayProvider,
) -> i32;

// ---------------------------------------------------------------------------
// Graphics / main-thread callback types (IUnityXRDisplay.h)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Vec4 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub w: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Pose {
    pub position: Vec3,
    pub rotation: Vec4,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rectf {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HalfAngles {
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub bottom: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Matrix4x4 {
    pub columns: [Vec4; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union ProjectionData {
    pub half_angles: HalfAngles,
    pub matrix: Matrix4x4,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Projection {
    /// [`PROJECTION_HALF_ANGLES`] or [`PROJECTION_MATRIX`].
    pub ty: i32,
    pub data: ProjectionData,
}

impl Default for Projection {
    fn default() -> Self {
        Projection {
            ty: 0,
            data: ProjectionData {
                half_angles: HalfAngles::default(),
            },
        }
    }
}

/// `kUnityXRProjectionTypeHalfAngles` / `kUnityXRProjectionTypeMatrix`.
pub const PROJECTION_HALF_ANGLES: i32 = 0;
pub const PROJECTION_MATRIX: i32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RenderParams {
    pub device_anchor_to_eye_pose: Pose,
    pub projection: Projection,
    pub occlusion_mesh_id: u32,
    pub texture_array_slice: i32,
    pub viewport_rect: Rectf,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RenderPass {
    pub texture_id: u32,
    pub culling_pass_index: u32,
    // Two, verified by `frame_desc_layout_matches_unity_header`: RenderPass is
    // 252 bytes and 4*252 + 4*100 + 8 = 1416, the documented `UnityXRNextFrameDesc`.
    pub render_params: [RenderParams; 2],
    pub render_params_count: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CullingPass {
    pub device_anchor_to_culling_pose: Pose,
    pub projection: Projection,
    pub separation: f32,
}

/// `UnityXRNextFrameDesc` — 1416 bytes.
///
/// Field order verified against `libXRSDKOpenVR.so`: `renderPassesCount` lives at
/// **0x580** (1408), i.e. after `cullingPasses`. Do not "tidy" it: the count
/// position is checked by `frame_desc_layout_matches_unity_header`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct NextFrameDesc {
    pub render_passes: [RenderPass; 4],
    pub culling_passes: [CullingPass; 4],
    pub render_passes_count: i32,
    pub mirror_blit_mode: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FocusPlane {
    pub point: Vec3,
    pub normal: Vec3,
    pub velocity: Vec3,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct AppSetup {
    pub single_pass_rendering: bool,
    pub _pad0: [u8; 3],
    pub render_viewport: Rectf,
    pub z_near: f32,
    pub z_far: f32,
    pub s_rgb: bool,
    pub use16bit_color_buffers: bool,
    pub _pad1: [u8; 2],
    pub texture_resolution_scale: f32,
    pub content_protection_enabled: bool,
    pub _pad2: [u8; 3],
    pub reprojection_mode: i32,
    pub focus_plane: FocusPlane,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FrameSetupHints {
    pub app_setup: AppSetup,
    pub changed_flags: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RenderingCapabilities {
    pub no_single_pass_rendering_support: bool,
    pub invalidate_render_state_after_each_callback: bool,
    pub skip_present_to_main_screen: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DisplayState {
    pub focus_lost: bool,
    pub display_is_transparent: bool,
    pub content_protection_enabled: bool,
    pub _pad: [u8; 1],
    pub reprojection_mode: i32,
    pub native_ptr: *mut c_void,
}

/// `UnityXRMirrorViewBlitInfo` (16 bytes, passed **by value**).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MirrorViewBlitInfo {
    pub mirror_rt_desc: *mut c_void,
    pub mirror_blit_mode: i32,
}

/// `UnityXRMirrorViewBlitDesc`; only the leading flags matter to us.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MirrorViewBlitDesc {
    pub native_blit_available: bool,
    pub native_blit_invalid_states: bool,
    pub _pad: [u8; 2],
    pub blit_params_count: i32,
    pub blit_params: [[u8; 40]; 6],
}

/// `UnityXRBlitParams` from the `IUnityXRDisplayInterface` header whose GUID
/// this module registers against: src id, array slice, the source rect and the
/// destination rect, each normalised. Order matters: `srcRect` comes before
/// `destRect`, and swapping them blits a crop of one eye full screen.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MirrorBlitParams {
    src_tex_id: i32,
    src_tex_array_slice: i32,
    src_x: f32,
    src_y: f32,
    src_w: f32,
    src_h: f32,
    dst_x: f32,
    dst_y: f32,
    dst_w: f32,
    dst_h: f32,
}

/// Reserved mirror blit modes (`kUnityXRMirrorBlit*`).
#[allow(dead_code)]
const MIRROR_BLIT_NONE: i32 = 0;
#[allow(dead_code)]
const MIRROR_BLIT_LEFT_EYE: i32 = -1;
const MIRROR_BLIT_RIGHT_EYE: i32 = -2;
const MIRROR_BLIT_SIDE_BY_SIDE: i32 = -3;
const MIRROR_BLIT_SIDE_BY_SIDE_OCCLUSION: i32 = -4;

/// `UnityXRMirrorViewRenderTargetDescriptor`, leading fields only: the scaled
/// size is what the blit has to fill.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MirrorRenderTargetDescriptor {
    rt_original_width: u16,
    rt_original_height: u16,
    rt_scaled_width: u16,
    rt_scaled_height: u16,
}

impl MirrorBlitParams {
    fn as_bytes(&self) -> &[u8; 40] {
        // SAFETY: `MirrorBlitParams` is `#[repr(C)]`, 40 bytes, all POD.
        unsafe { &*(self as *const Self as *const [u8; 40]) }
    }
}

/// `UnityXRRenderTextureDesc` (v9, 48 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RenderTextureDesc {
    pub color_format: i32,
    pub _pad0: i32,
    pub color: *mut c_void,
    pub depth_format: i32,
    pub _pad1: i32,
    pub depth: *mut c_void,
    pub width: u32,
    pub height: u32,
    pub texture_array_length: u32,
    pub flags: u32,
}

impl Default for RenderTextureDesc {
    fn default() -> Self {
        // SAFETY: all-zero is valid for this plain-old-data struct.
        unsafe { std::mem::zeroed() }
    }
}

/// `UnityXRDisplayProvider` — main-thread callbacks (24 bytes).
#[repr(C)]
pub struct MainThreadProvider {
    pub user_data: *mut c_void,
    pub update_display_state:
        Option<extern "C" fn(*mut c_void, *mut c_void, *mut DisplayState) -> i32>,
    pub query_mirror_view_blit_desc: Option<
        extern "C" fn(*mut c_void, *mut c_void, MirrorViewBlitInfo, *mut MirrorViewBlitDesc) -> i32,
    >,
}

unsafe impl Sync for MainThreadProvider {}

/// `UnityXRDisplayGraphicsThreadProvider` — graphics-thread callbacks (48 bytes).
#[repr(C)]
pub struct GfxThreadProvider {
    pub user_data: *mut c_void,
    pub start: Option<extern "C" fn(*mut c_void, *mut c_void, *mut RenderingCapabilities) -> i32>,
    pub submit_current_frame: Option<extern "C" fn(*mut c_void, *mut c_void) -> i32>,
    pub populate_next_frame_desc: Option<
        extern "C" fn(*mut c_void, *mut c_void, *const FrameSetupHints, *mut NextFrameDesc) -> i32,
    >,
    pub stop: Option<extern "C" fn(*mut c_void, *mut c_void) -> i32>,
    pub blit_to_mirror_view_render_target:
        Option<extern "C" fn(*mut c_void, *mut c_void, MirrorViewBlitInfo) -> i32>,
}

unsafe impl Sync for GfxThreadProvider {}

/// `IUnityXRDisplayInterface` vtable prefix (slots 0..=5).
#[repr(C)]
struct DisplayVtable {
    register_lifecycle: Option<RegisterDisplayProviderFn>,
    register_main: Option<unsafe extern "C" fn(*mut c_void, *const MainThreadProvider) -> i32>,
    register_gfx: Option<unsafe extern "C" fn(*mut c_void, *const GfxThreadProvider) -> i32>,
    create_texture:
        Option<unsafe extern "C" fn(*mut c_void, *const RenderTextureDesc, *mut u32) -> i32>,
    query_texture: Option<unsafe extern "C" fn(*mut c_void, u32, *mut RenderTextureDesc) -> i32>,
    destroy_texture: Option<unsafe extern "C" fn(*mut c_void, u32) -> i32>,
}

/// The live `IUnityXRDisplayInterface*`, kept for texture allocation.
static IFACE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// True once Unity accepted our lifecycle provider for the current process.
static REGISTERED: AtomicBool = AtomicBool::new(false);

fn iface() -> *mut c_void {
    IFACE.load(Ordering::Acquire)
}

/// Eye textures Unity renders into (one per eye, reused every frame).
///
/// In single-pass instanced mode both render passes point at the *same* id
/// (one 2D array, one slice per eye). [`EyeTextures::pass_ids`] expands that
/// into the two ids the frame descriptor, the mirror blit and the submit path
/// need.
#[derive(Default, Clone, Copy)]
struct EyeTextures {
    ids: [Option<u32>; 2],
    /// True when `ids[0]` is a texture array holding both eyes (`ids[1]` is
    /// then the same id).
    array: bool,
    extent: Option<(u32, u32)>,
}

static EYE_TEXTURES: Mutex<EyeTextures> = Mutex::new(EyeTextures {
    ids: [None, None],
    array: false,
    extent: None,
});

/// Size Unity asked the mirror to draw into (the Game View), packed as
/// `width << 32 | height`. Zero until Unity queries the mirror blit.
static MIRROR_TARGET: AtomicU64 = AtomicU64::new(0);
/// Resolution Unity's eye textures should be rendered at.
///
/// Always the runtime's own reported size: the same texture is what the Vulkan
/// blit copies into the OpenXR swapchain, whose views have that aspect. Making
/// it follow the Game View would stretch the headset image instead.
fn unity_eye_extent() -> Option<(u32, u32)> {
    crate::live::render_extent().filter(|&(w, h)| w > 0 && h > 0)
}

impl EyeTextures {
    /// The texture id to put in render pass `eye`: the array itself when there
    /// is one, otherwise the per-eye texture.
    fn pass_id(&self, eye: usize) -> Option<u32> {
        if self.array {
            self.ids[0]
        } else {
            self.ids.get(eye).copied().flatten()
        }
    }

    fn pass_ids(&self) -> Option<[u32; 2]> {
        Some([self.pass_id(0)?, self.pass_id(1)?])
    }
}

extern "C" fn on_initialize(display: *mut c_void, _user: *mut c_void) -> i32 {
    DISPLAY_HANDLE.store(display, Ordering::Release);
    log::info!("[openxr-shim] XRDisplay provider: Initialize (display={display:p})");
    // SAFETY: `display` is Unity's live handle for this subsystem.
    unsafe { register_thread_providers(display) }
}

extern "C" fn on_start(display: *mut c_void, _user: *mut c_void) -> i32 {
    DISPLAY_HANDLE.store(display, Ordering::Release);
    log::info!(
        "[openxr-shim] XRDisplay provider: Start (display={display:p}, session={})",
        crate::ffi::has_session()
    );
    // Create the eye textures here, on the main thread, so the graphics-thread
    // Populate callback performs no Unity texture calls (which can deadlock
    // when Unity's main thread is waiting on the graphics thread).
    if let Some(extent) = unity_eye_extent() {
        if ensure_eye_textures(extent).is_none() {
            log::warn!("[openxr-shim] XRDisplay: eye texture creation at Start failed");
        }
    } else {
        log::warn!("[openxr-shim] XRDisplay: no render extent at Start; textures deferred");
    }
    SUBSYSTEM_SUCCESS
}

extern "C" fn on_stop(_display: *mut c_void, _user: *mut c_void) {
    log::info!("[openxr-shim] XRDisplay provider: Stop");
}

extern "C" fn on_shutdown(_display: *mut c_void, _user: *mut c_void) {
    DISPLAY_HANDLE.store(std::ptr::null_mut(), Ordering::Release);
    crate::render_source::clear();
    log::info!("[openxr-shim] XRDisplay provider: Shutdown");
}

/// Register the main-thread and graphics-thread callback sets on `handle`.
///
/// # Safety
/// `handle` must be the `UnityXRDisplay*` Unity passed to `Initialize`, and
/// `IFACE` must have been stored by [`register`].
unsafe fn register_thread_providers(handle: *mut c_void) -> i32 {
    let iface = iface();
    if iface.is_null() {
        log::warn!("[openxr-shim] XRDisplay: interface missing, cannot register thread providers");
        return SUBSYSTEM_SUCCESS;
    }
    // SAFETY: iface is the live interface stored in `register`.
    let vt = unsafe { &*(iface as *const DisplayVtable) };

    match vt.register_main {
        Some(f) => {
            let code = unsafe { f(handle, &MAIN_PROVIDER) };
            log::info!("[openxr-shim] XRDisplay: main-thread provider registered (code {code})");
        }
        None => log::warn!("[openxr-shim] XRDisplay: RegisterProvider slot missing"),
    }
    match vt.register_gfx {
        Some(f) => {
            let code = unsafe { f(handle, &GFX_PROVIDER) };
            log::info!(
                "[openxr-shim] XRDisplay: graphics-thread provider registered (code {code})"
            );
        }
        None => {
            log::warn!("[openxr-shim] XRDisplay: RegisterProviderForGraphicsThread slot missing")
        }
    }
    SUBSYSTEM_SUCCESS
}

// --- main thread callbacks -------------------------------------------------

extern "C" fn main_update_display_state(
    _display: *mut c_void,
    _user: *mut c_void,
    state: *mut DisplayState,
) -> i32 {
    let n = MAIN_CALLS.fetch_add(1, Ordering::Relaxed);
    let focused = crate::ffi::session_render_ready();
    if n < 4 || n.is_multiple_of(600) {
        log::info!(
            "[openxr-shim] main UpdateDisplayState #{n} (session={}, raw_state={}, ready={}, should_render={})",
            crate::ffi::has_session(),
            crate::ffi::session_state_raw(),
            focused,
            crate::ffi::session_should_render()
        );
        // 3 = SYNCHRONIZED, 4 = VISIBLE, 5 = FOCUSED. Only FOCUSED means the
        // runtime composites our layers; anything lower and the headset shows
        // the SteamVR environment while we happily submit frames into the void.
        if !focused {
            log::warn!(
                "[openxr-shim] session state {} is not FOCUSED: SteamVR will not composite \
                 the app (wear the headset / close the SteamVR dashboard); we still submit frames",
                crate::ffi::session_state_raw()
            );
        }
    }
    if !state.is_null() {
        // SAFETY: Unity owns `state`; it is writable for this call.
        let s = unsafe { &mut *state };
        // Always false, on purpose. The session is briefly SYNCHRONIZED (3) on
        // start-up and VISIBLE (4) whenever SteamVR has not granted focus yet;
        // reporting `focus_lost = true` at that point makes Unity latch "lost"
        // and stop rendering into the XR eye textures altogether - the Game view
        // then freezes on its last frame and the headset stays black even after
        // the session reaches FOCUSED. The real plugin keeps this false too.
        s.focus_lost = false;
        s.display_is_transparent = false;
        s.content_protection_enabled = false;
        // kUnityXRReprojectionModeNone
        s.reprojection_mode = 3;
        s.native_ptr = std::ptr::null_mut();
    }
    SUBSYSTEM_SUCCESS
}

extern "C" fn main_query_mirror_view_blit_desc(
    _display: *mut c_void,
    _user: *mut c_void,
    info: MirrorViewBlitInfo,
    out: *mut MirrorViewBlitDesc,
) -> i32 {
    if out.is_null() {
        return SUBSYSTEM_SUCCESS;
    }
    // SAFETY: Unity provides a writable descriptor.
    let d = unsafe { &mut *out };
    let ids = {
        let cache = EYE_TEXTURES.lock().unwrap_or_else(|e| e.into_inner());
        cache.pass_ids()
    };
    let array = {
        let cache = EYE_TEXTURES.lock().unwrap_or_else(|e| e.into_inner());
        cache.array
    };
    // A texture array holds both eyes in two slices; the per-eye textures are
    // two separate images and both live in slice 0.
    let (left_slice, right_slice) = if array { (0, 1) } else { (0, 0) };
    let eye_extent = {
        let cache = EYE_TEXTURES.lock().unwrap_or_else(|e| e.into_inner());
        cache.extent
    };

    d.native_blit_available = false;
    d.native_blit_invalid_states = false;
    d.blit_params_count = 0;

    if let Some([left, right]) = ids {
        let target = mirror_target_size(info.mirror_rt_desc);
        let mode = info.mirror_blit_mode;

        if let Some((width, height)) = target {
            MIRROR_TARGET.store(((width as u64) << 32) | height as u64, Ordering::Relaxed);
        }

        let mut params: Vec<MirrorBlitParams> = Vec::with_capacity(2);
        let mut push_eye = |params: &mut Vec<MirrorBlitParams>,
                            id: u32,
                            slice: i32,
                            slot: (f32, f32, f32, f32)| {
            params.push(MirrorBlitParams {
                src_tex_id: id as i32,
                src_tex_array_slice: slice,
                ..fit_mirror_slot(eye_extent, target, slot)
            });
        };

        match mode {
            MIRROR_BLIT_RIGHT_EYE => {
                push_eye(&mut params, right, right_slice, (0.0, 0.0, 1.0, 1.0))
            }
            MIRROR_BLIT_SIDE_BY_SIDE | MIRROR_BLIT_SIDE_BY_SIDE_OCCLUSION => {
                push_eye(&mut params, left, left_slice, (0.0, 0.0, 0.5, 1.0));
                push_eye(&mut params, right, right_slice, (0.5, 0.0, 0.5, 1.0));
            }
            _ => push_eye(&mut params, left, left_slice, (0.0, 0.0, 1.0, 1.0)),
        }

        for (index, param) in params.iter().enumerate().take(6) {
            d.blit_params[index] = *param.as_bytes();
        }
        d.blit_params_count = params.len() as i32;

        static LOGGED: AtomicBool = AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            log::info!(
                "[openxr-shim] mirror: {} blit param(s) mode={} (eye ids {} / {}), eye={:?} target={:?}",
                params.len(),
                mode,
                left,
                right,
                eye_extent,
                target
            );
        }
    }
    SUBSYSTEM_SUCCESS
}

/// Size of the mirror render target, when Unity describes it.
fn mirror_target_size(desc: *const c_void) -> Option<(u32, u32)> {
    if desc.is_null() {
        return None;
    }
    // SAFETY: Unity passes a live `UnityXRMirrorViewRenderTargetDescriptor`.
    let target = unsafe { *(desc as *const MirrorRenderTargetDescriptor) };
    let width = target.rt_scaled_width.max(target.rt_original_width) as u32;
    let height = target.rt_scaled_height.max(target.rt_original_height) as u32;
    (width > 0 && height > 0).then_some((width, height))
}

/// Blit rects of one eye inside `slot`.
///
/// The eye image is the runtime's aspect (nearly square), the Game View is a
/// wide window: neither letterboxing (a narrow strip in the middle) nor
/// stretching (a distorted picture) is acceptable. The image fills the slot by
/// cropping its long side to the slot's aspect, so the Game View shows the eye
/// image edge to edge, undistorted.
fn fit_mirror_slot(
    eye: Option<(u32, u32)>,
    target: Option<(u32, u32)>,
    slot: (f32, f32, f32, f32),
) -> MirrorBlitParams {
    let mut src = (0.0f32, 0.0f32, 1.0f32, 1.0f32);
    if let (Some((eye_w, eye_h)), Some((target_w, target_h))) = (eye, target) {
        let eye_aspect = eye_w as f32 / eye_h.max(1) as f32;
        let slot_aspect = (slot.2 * target_w as f32) / (slot.3 * target_h as f32).max(1.0);
        if eye_aspect > 0.0 && slot_aspect > 0.0 && (eye_aspect - slot_aspect).abs() > 1e-4 {
            if slot_aspect > eye_aspect {
                // Target is wider: keep the full width, crop top and bottom.
                let height = eye_aspect / slot_aspect;
                src = (0.0, (1.0 - height) * 0.5, 1.0, height);
            } else {
                // Target is taller: keep the full height, crop left and right.
                let width = slot_aspect / eye_aspect;
                src = ((1.0 - width) * 0.5, 0.0, width, 1.0);
            }
        }
    }
    MirrorBlitParams {
        src_x: src.0,
        src_y: src.1,
        src_w: src.2,
        src_h: src.3,
        dst_x: slot.0,
        dst_y: slot.1,
        dst_w: slot.2,
        dst_h: slot.3,
        ..Default::default()
    }
}

// --- graphics thread callbacks --------------------------------------------

extern "C" fn gfx_start(
    _display: *mut c_void,
    _user: *mut c_void,
    caps: *mut RenderingCapabilities,
) -> i32 {
    if !caps.is_null() {
        // SAFETY: Unity provides a writable capabilities struct.
        let c = unsafe { &mut *caps };
        // We submit one texture per eye (multi-pass): no swapchain array needed.
        c.no_single_pass_rendering_support = true;
        // Do NOT ask Unity to invalidate its render state after every callback.
        // With `true`, the state Unity needs is thrown away right around
        // `PopulateNextFrameDesc`, and it ends up drawing nothing into the eye
        // textures (readback showed unity_eye = 0). The reference OpenVR plugin
        // leaves this off.
        c.invalidate_render_state_after_each_callback = false;
        c.skip_present_to_main_screen = false;
    }
    log::info!(
        "[openxr-shim] XRDisplay gfx: Start (session={})",
        crate::ffi::has_session()
    );
    SUBSYSTEM_SUCCESS
}

extern "C" fn gfx_populate_next_frame_desc(
    _display: *mut c_void,
    _user: *mut c_void,
    hints: *const FrameSetupHints,
    desc: *mut NextFrameDesc,
) -> i32 {
    let n = POP_CALLS.fetch_add(1, Ordering::Relaxed);
    trace_pop(n, "enter");
    crate::ffi::guarded(1, || populate_impl(n, hints, desc))
}

/// Log the first few frames in full, then one every ~10 s, to keep the log small.
fn trace_pop(n: u32, msg: &str) {
    if n < 6 || n.is_multiple_of(600) {
        log::info!("[openxr-shim] populate #{n}: {msg}");
    }
}

static POP_CALLS: AtomicU32 = AtomicU32::new(0);
static SUB_CALLS: AtomicU32 = AtomicU32::new(0);
static MAIN_CALLS: AtomicU32 = AtomicU32::new(0);

extern "C" fn gfx_submit_current_frame(_display: *mut c_void, _user: *mut c_void) -> i32 {
    let n = SUB_CALLS.fetch_add(1, Ordering::Relaxed);
    if n < 6 || n.is_multiple_of(600) {
        log::info!("[openxr-shim] submit #{n}");
    }
    crate::ffi::guarded(1, submit_impl)
}

extern "C" fn gfx_stop(_display: *mut c_void, _user: *mut c_void) -> i32 {
    log::info!("[openxr-shim] XRDisplay gfx: Stop");
    crate::render_source::clear();
    SUBSYSTEM_SUCCESS
}

extern "C" fn gfx_blit_to_mirror(
    _display: *mut c_void,
    _user: *mut c_void,
    _info: MirrorViewBlitInfo,
) -> i32 {
    SUBSYSTEM_SUCCESS
}

static MAIN_PROVIDER: MainThreadProvider = MainThreadProvider {
    user_data: std::ptr::null_mut(),
    update_display_state: Some(main_update_display_state),
    query_mirror_view_blit_desc: Some(main_query_mirror_view_blit_desc),
};

static GFX_PROVIDER: GfxThreadProvider = GfxThreadProvider {
    user_data: std::ptr::null_mut(),
    start: Some(gfx_start),
    submit_current_frame: Some(gfx_submit_current_frame),
    populate_next_frame_desc: Some(gfx_populate_next_frame_desc),
    stop: Some(gfx_stop),
    blit_to_mirror_view_render_target: Some(gfx_blit_to_mirror),
};

/// The lifecycle provider Unity calls on the main thread.
static PROVIDER: DisplayProvider = DisplayProvider {
    user_data: std::ptr::null_mut(),
    initialize: Some(on_initialize),
    start: Some(on_start),
    stop: Some(on_stop),
    shutdown: Some(on_shutdown),
};

/// Unity's `UnityXRDisplay*`, when a subsystem is running.
pub fn display_handle() -> *mut c_void {
    DISPLAY_HANDLE.load(Ordering::Acquire)
}

/// True once Unity accepted the provider.
pub fn is_registered() -> bool {
    REGISTERED.load(Ordering::Acquire)
}

/// Forget the registration (called when XR unloads).
pub fn mark_unregistered() {
    REGISTERED.store(false, Ordering::Release);
}

/// Reason the last registration attempt failed.
pub fn registration_error() -> Option<String> {
    REGISTER_ERROR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Register the display provider with Unity.
///
/// Must run inside `UnityPluginLoad`, before XR initialises.
///
/// # Safety
/// `unity_interfaces` must be the pointer Unity passes to `UnityPluginLoad`.
pub unsafe fn register(unity_interfaces: *mut c_void) -> Result<(), String> {
    let set_error = |msg: String| -> Result<(), String> {
        *REGISTER_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.clone());
        Err(msg)
    };

    if unity_interfaces.is_null() {
        return set_error("null IUnityInterfaces".to_string());
    }

    // SAFETY: the GUID is the one validated at runtime by `xr_sdk::probe`.
    let iface = unsafe { fetch_interface(unity_interfaces, &GUID_XR_DISPLAY) };
    if iface.is_null() {
        return set_error(format!(
            "IUnityXRDisplayInterface not returned for GUID {:016x}/{:016x}",
            guid_high(&GUID_XR_DISPLAY),
            guid_low(&GUID_XR_DISPLAY)
        ));
    }
    IFACE.store(iface, Ordering::Release);

    // SAFETY: slot 0 is `RegisterLifecycleProvider`.
    let vt = unsafe { &*(iface as *const DisplayVtable) };
    let Some(register_fn) = vt.register_lifecycle else {
        return set_error("RegisterLifecycleProvider slot missing".to_string());
    };

    let plugin = std::ffi::CString::new(PLUGIN_NAME).expect("no NUL in name");
    let display = std::ffi::CString::new(DISPLAY_ID).expect("no NUL in id");

    // SAFETY: `iface` is live; slot 0 only stores our provider.
    let code = unsafe {
        register_fn(
            plugin.as_ptr(),
            display.as_ptr(),
            &PROVIDER as *const DisplayProvider,
        )
    };

    if code == SUBSYSTEM_SUCCESS {
        log::info!(
            "[openxr-shim] XRDisplay provider registered as \"{PLUGIN_NAME}\" / \"{DISPLAY_ID}\""
        );
        *REGISTER_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = None;
        REGISTERED.store(true, Ordering::Release);
        Ok(())
    } else {
        REGISTERED.store(false, Ordering::Release);
        set_error(format!("RegisterDisplayProvider returned {code}"))
    }
}

// ---------------------------------------------------------------------------
// Frame population / submission
// ---------------------------------------------------------------------------

/// Make sure Unity-owned eye textures exist at `extent`; return their ids.
fn ensure_eye_textures(extent: (u32, u32)) -> Option<(EyeTextures, [u32; 2])> {
    let handle = display_handle();
    let iface = iface();
    if handle.is_null() || iface.is_null() {
        return None;
    }
    // SAFETY: live interface stored in `register`.
    let vt = unsafe { &*(iface as *const DisplayVtable) };
    let mut cache = EYE_TEXTURES.lock().unwrap_or_else(|e| e.into_inner());

    if cache.extent == Some(extent) && cache.ids.iter().all(Option::is_some) {
        let l = cache.ids[0]?;
        let r = cache.ids[1]?;
        let kind = EyeTextures {
            ids: cache.ids,
            array: cache.array,
            extent: cache.extent,
        };
        return Some((kind, [l, r]));
    }

    // Resolution or colour space changed: recreate.
    if let Some(destroy) = vt.destroy_texture {
        for id in cache.ids.iter().flatten() {
            // SAFETY: id came from CreateTexture on this very handle.
            unsafe { destroy(handle, *id) };
        }
    }
    cache.ids = [None, None];
    cache.array = false;
    cache.extent = None;

    let Some(create) = vt.create_texture else {
        log::warn!("[openxr-shim] XRDisplay: CreateTexture slot missing");
        return None;
    };

    let desc = RenderTextureDesc {
        // kUnityXRRenderTextureFormatBGRA32 -> VK_FORMAT_B8G8R8A8_SRGB (44),
        // which is also the swapchain format we prefer, so the blit is a copy.
        color_format: 1,
        color: std::ptr::null_mut(), // kUnityXRRenderTextureIdDontCare
        // kUnityXRDepthTextureFormat24bitOrGreater
        depth_format: 0,
        depth: std::ptr::null_mut(),
        width: extent.0,
        height: extent.1,
        texture_array_length: 1,
        // kUnityXRRenderTextureFlagsRenderTarget (1) | Sampled (2) | SRGB (1 << 4).
        //
        // RenderTarget + Sampled are mandatory for us: Unity creates the texture
        // with the matching Vulkan usages, and without them reading the texture
        // to copy it into the OpenXR swapchain is invalid - the copy silently
        // produces nothing (black headset) and a readback kills the device.
        flags: 0b1_0011,
        ..Default::default()
    };

    // Single-pass instanced renders both eyes into the slices of ONE texture
    // array. Unity only ever sees one texture id in that mode, so two separate
    // textures would leave the right eye (and "both eyes") with no image at
    // all. The mode is whatever Unity pushed to `NativeConfig_SetRenderMode`
    // before starting the session.
    let single_pass = crate::native_config_ext::NativeConfig_GetRenderMode()
        == crate::native_config_ext::RENDER_MODE_SINGLE_PASS_INSTANCED;

    let mut ids = [0u32; 2];
    if single_pass {
        let array_desc = RenderTextureDesc {
            texture_array_length: 2,
            ..desc
        };
        let mut id = 0u32;
        // SAFETY: `handle` is live; `array_desc` outlives the call.
        let code = unsafe { create(handle, &array_desc, &mut id) };
        if code != SUBSYSTEM_SUCCESS {
            log::warn!("[openxr-shim] XRDisplay: CreateTexture(array x2) failed: {code}");
            return None;
        }
        ids = [id, id];
        cache.array = true;
        cache.ids = [Some(id), Some(id)];
        cache.extent = Some(extent);
        log::info!(
            "[openxr-shim] XRDisplay: created eye texture array {}x{} x2 slices (id {})",
            extent.0,
            extent.1,
            id
        );
        return Some((*cache, ids));
    }

    for (eye, slot) in ids.iter_mut().enumerate() {
        let mut id = 0u32;
        // SAFETY: `handle` is live; `desc` outlives the call.
        let code = unsafe { create(handle, &desc, &mut id) };
        if code != SUBSYSTEM_SUCCESS {
            log::warn!("[openxr-shim] XRDisplay: CreateTexture(eye {eye}) failed: {code}");
            return None;
        }
        *slot = id;
    }

    cache.ids = [Some(ids[0]), Some(ids[1])];
    cache.extent = Some(extent);
    log::info!(
        "[openxr-shim] XRDisplay: created eye textures {}x{} (ids {} / {})",
        extent.0,
        extent.1,
        ids[0],
        ids[1]
    );
    Some((*cache, ids))
}

/// Query the Vulkan format Unity actually allocated for an eye texture.
#[allow(dead_code)]
fn eye_texture_format(id: u32) -> Option<i32> {
    let handle = display_handle();
    let iface = iface();
    if handle.is_null() || iface.is_null() {
        return None;
    }
    // SAFETY: live interface stored in `register`.
    let vt = unsafe { &*(iface as *const DisplayVtable) };
    let query = vt.query_texture?;
    let mut desc = RenderTextureDesc::default();
    // SAFETY: id came from CreateTexture on this handle.
    let code = unsafe { query(handle, id, &mut desc) };
    if code != SUBSYSTEM_SUCCESS || desc.color.is_null() {
        return None;
    }
    // SAFETY: `desc.color` is the live native texture Unity allocated.
    let img = unsafe { crate::unity_vulkan::access_texture(desc.color) }?;
    Some(img.format)
}

/// Conjugate of a quaternion `(x, y, z, w)`.
fn quat_conj(q: [f32; 4]) -> [f32; 4] {
    [-q[0], -q[1], -q[2], q[3]]
}

/// Hamilton product `a * b`.
fn quat_mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

/// Rotate `v` by unit quaternion `q`.
fn quat_rotate_vec(q: [f32; 4], v: [f32; 3]) -> [f32; 3] {
    let qv = [q[0], q[1], q[2]];
    let t = [
        2.0 * (qv[1] * v[2] - qv[2] * v[1]),
        2.0 * (qv[2] * v[0] - qv[0] * v[2]),
        2.0 * (qv[0] * v[1] - qv[1] * v[0]),
    ];
    [
        v[0] + q[3] * t[0] + (qv[1] * t[2] - qv[2] * t[1]),
        v[1] + q[3] * t[1] + (qv[2] * t[0] - qv[0] * t[2]),
        v[2] + q[3] * t[2] + (qv[0] * t[1] - qv[1] * t[0]),
    ]
}

fn half_angles_for_view(fov: [f32; 4]) -> HalfAngles {
    HalfAngles {
        left: fov[0].tan(),
        right: fov[1].tan(),
        top: fov[2].tan(),
        bottom: fov[3].tan(),
    }
}

/// Off-axis perspective projection from tangential half-angles, column-major
/// (Unity's matrix layout), OpenXR convention (right-handed, looking down -Z,
/// depth 0..1).
///
/// Unity's XR path *adds* the eye rotation to the projection, then applies
/// `camera.worldToCameraMatrix` to it:
///
/// ```text
/// deviceAnchorToEyePose   rotation = R_eye^-1 * R_anchor
/// deviceAnchorToEyePose   position = R_anchor^-1 * (head_eye - head_anchor)
/// ```
///
/// For a splay-free headset `R_eye^-1 * R_anchor` is the identity rotation plus
/// the few-degrees toe-in, so the R·P product below puts the eye offset in view
/// space exactly where OpenXR measured it. When the head is rotated the
/// rotation terms do **not** cancel and the eye projection ends up rotated by
/// `R_anchor` *relative to its own projection space* (Unity separates the two).
///
/// Pure so the convention (sign of the Z row, handedness of the X row) is
/// covered by a unit test without a headset.
fn projection_from_half_angles(fov: [f32; 4]) -> Matrix4x4 {
    let (tan_left, tan_right, tan_up, tan_down) =
        (fov[0].tan(), fov[1].tan(), fov[2].tan(), fov[3].tan());
    let tan_width = tan_right - tan_left;
    let tan_height = tan_up - tan_down;
    // A degenerate FOV would divide by zero; Unity never sends one.
    let (tan_width, tan_height) = if tan_width > 1e-6 && tan_height > 1e-6 {
        (tan_width, tan_height)
    } else {
        (1.0, 1.0)
    };

    // SYMMETRIC frustum on purpose.
    //
    // Unity composes the eye projection itself:
    //
    //   P = M * Project(p, m02 = eyeOffset)
    //
    // where `M` is `deviceAnchorToEyePose` in matrix form, `Project` is a
    // symmetric perspective of the size we send, and `m02`/`m12` are Unity's own
    // per-eye off-centre terms. Passing OpenXR's asymmetric tangents
    // (`(tanR + tanL) / tanW`) in the *third column* adds a second off-centre
    // term on top of Unity's, and because that term does not change sign per
    // eye (it is the same -0.242 on both) the two eyes lose their convergence:
    // the right eye ends up displaced by the eye *positions* alone. That is the
    // "right eye shifted in the mirror" bug. The angular asymmetry of the eye
    // (the toe-out) is carried by `deviceAnchorToEyePose`'s rotation, which is
    // exactly what Unity expects.
    //
    // Depth is 0..1 (`w_clip = -z`), OpenXR/Vulkan convention.
    let column = |x: f32, y: f32, z: f32, w: f32| Vec4 { x, y, z, w };
    Matrix4x4 {
        columns: [
            column(2.0 / tan_width, 0.0, 0.0, 0.0),
            column(0.0, 2.0 / tan_height, 0.0, 0.0),
            column(0.0, 0.0, -1.0, -1.0),
            column(0.0, 0.0, -0.001, 0.0),
        ],
    }
}

/// Quaternion `(x, y, z, w)` for a rotation of `angle` radians about `axis`.
///
/// Unused for now: kept with its tests so the eye-rotation maths stays covered
/// if the toe-out is needed again.
#[allow(dead_code)]
fn quat_from_axis_angle(axis: [f32; 3], angle: f32) -> [f32; 4] {
    let len = (axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2]).sqrt();
    if len < 1e-6 || angle.abs() < 1e-9 {
        return [0.0, 0.0, 0.0, 1.0];
    }
    let (s, c) = ((angle * 0.5).sin(), (angle * 0.5).cos());
    [axis[0] / len * s, axis[1] / len * s, axis[2] / len * s, c]
}

fn populate_impl(n: u32, hints: *const FrameSetupHints, desc: *mut NextFrameDesc) -> i32 {
    if desc.is_null() {
        trace_pop(n, "null desc");
        return SUBSYSTEM_SUCCESS;
    }
    // SAFETY: Unity passes a writable `UnityXRNextFrameDesc`.
    let d = unsafe { &mut *desc };
    // Start from a fully zeroed descriptor; we set what we need below.
    //
    // The old code passed a count of `1`, which zeroed exactly ONE BYTE and left
    // every other field (`render_passes[2..4]`, the culling passes, the counts)
    // holding whatever Unity had put there.
    // SAFETY: `desc` is a writable `UnityXRNextFrameDesc` owned by Unity.
    unsafe { std::ptr::write_bytes(desc as *mut u8, 0u8, std::mem::size_of::<NextFrameDesc>()) };

    // Log what Unity *asks* for: if `single_pass_rendering` is true while we
    // create single-slice textures, Unity renders into a texture array we never
    // see, and the eye textures stay black forever.
    if !hints.is_null() && n < 4 {
        // SAFETY: Unity passes a live `FrameSetupHints`.
        let h = unsafe { &*hints };
        log::info!(
            "[openxr-shim] populate #{n}: hints single_pass={} viewport={{x:{},y:{},w:{},h:{}}} znear={} zfar={} srgb={} use16={} scale={} changed=0x{:x}",
            h.app_setup.single_pass_rendering,
            h.app_setup.render_viewport.x,
            h.app_setup.render_viewport.y,
            h.app_setup.render_viewport.width,
            h.app_setup.render_viewport.height,
            h.app_setup.z_near,
            h.app_setup.z_far,
            h.app_setup.s_rgb,
            h.app_setup.use16bit_color_buffers,
            h.app_setup.texture_resolution_scale,
            h.changed_flags
        );
    }
    let _ = hints;
    // Eye textures are created at Start (main thread); this is a cache lookup.
    let Some(extent) = unity_eye_extent() else {
        trace_pop(n, "no live render extent (session not ready)");
        return SUBSYSTEM_SUCCESS;
    };

    let Some((eyes, ids)) = ensure_eye_textures(extent) else {
        trace_pop(n, "eye textures unavailable");
        return SUBSYSTEM_SUCCESS;
    };

    // wait → begin → locate for this frame.
    if !crate::ffi::populate_frame() {
        trace_pop(n, "populate_frame (wait/begin/locate) failed");
        // No session yet: tell Unity not to render.
        return SUBSYSTEM_SUCCESS;
    }

    // Frame pacing when the headset is idle.
    //
    // While the session is visible, `xrWaitFrame` already paces us to the
    // headset refresh rate. As soon as the runtime stops asking for frames
    // (headset in standby, app not composited) `xrWaitFrame` returns
    // immediately and Unity would render as fast as the GPU allows — burning a
    // full GPU load on a display nobody is looking at. Sleeping here caps the
    // loop at roughly the headset rate instead, so the frame rate drops with
    // the headset instead of spiking.
    if !crate::ffi::session_should_render() {
        std::thread::sleep(std::time::Duration::from_millis(11));
    }

    let views = crate::live::current_views();
    if views.is_empty() {
        trace_pop(n, "no located views");
        return SUBSYSTEM_SUCCESS;
    }

    d.render_passes_count = 2;
    // Use the camera pose the app renders from, not a guess.
    //
    // `deviceAnchorToEyePose` is expressed in the device anchor, which is the
    // XR camera's own transform (what the input subsystem publishes as
    // `XRNode.CenterEye`, and what the app's camera follows). It is *not* the
    // midpoint of the two eyes: Unity computes the eye pose as
    // `R(p) * V_p` with `p` the app camera and `V_p` its view matrix, while on
    // the OpenXR side we describe the eye as `R(anchor) * v * t` in the anchor
    // space (`v` = the same camera-pose-independent head->eye view, `t` = the
    // app's tracking offset, which the runtime already folded into the eye
    // pose). The two agree only when `R(p) * V_p == R(anchor) * v`, i.e. when
    // `anchor` is the camera pose p and `R_eye * R_anchor^-1` is the eye
    // rotation. Any other anchor (the old code used the midpoint with the left
    // eye's rotation) adds a constant offset in *anchor* space, and because the
    // two eye rotations differ by their toe-in it moves the right eye further
    // than the left: exactly the "right eye is shifted in the mirror" symptom.
    let anchor = crate::live::eye_anchor().unwrap_or(views[0].0);
    let anchor_inv = quat_conj(anchor.orientation);
    let head_pos = anchor.position;
    if n < 4 && views.len() >= 2 {
        let dx = views[1].0.position[0] - views[0].0.position[0];
        let dy = views[1].0.position[1] - views[0].0.position[1];
        let dz = views[1].0.position[2] - views[0].0.position[2];
        log::info!(
            "[openxr-shim] populate #{n}: eye IPD = {:.4} m (delta {:.4},{:.4},{:.4}); fovL=[{:.3},{:.3},{:.3},{:.3}] fovR=[{:.3},{:.3},{:.3},{:.3}]",
            (dx * dx + dy * dy + dz * dz).sqrt(),
            dx, dy, dz,
            views[0].1[0], views[0].1[1], views[0].1[2], views[0].1[3],
            views[1].1[0], views[1].1[1], views[1].1[2], views[1].1[3],
        );
    }
    for eye in 0..2 {
        let (pose, fov) = views.get(eye).copied().unwrap_or(views[0]);
        let delta = [
            pose.position[0] - head_pos[0],
            pose.position[1] - head_pos[1],
            pose.position[2] - head_pos[2],
        ];
        let p_rel = quat_rotate_vec(anchor_inv, delta);
        let q_rel = quat_mul(anchor_inv, pose.orientation);
        // Unity adds this rotation to the projection and then applies its own
        // `worldToCameraMatrix`. Passing the *absolute* eye FOV half-angles
        // (the old `half_angles` projection) made Unity build the frustum from
        // the OpenXR tangents and then rotate it by `R_eye * R_anchor^-1`
        // *again*, which rules out any asymmetry between Unity's own
        // projection and the one the app samples `GetStereoProjectionMatrix`
        // with - so the mirror, which builds its reflection from that matrix,
        // ended up with the right eye displaced. A full projection matrix makes
        // Unity use exactly the frustum OpenXR asked for.
        //
        let projection = Projection {
            ty: PROJECTION_HALF_ANGLES,
            data: ProjectionData {
                half_angles: half_angles_for_view(fov),
            },
        };
        let rp = &mut d.render_passes[eye];
        rp.texture_id = ids[eye];
        rp.culling_pass_index = eye as u32;
        rp.render_params_count = 1;
        rp.render_params[0] = RenderParams {
            device_anchor_to_eye_pose: Pose {
                position: Vec3 {
                    // Lateral eye offset. The anchor is the app camera, and
                    // Unity places the eye on `+X` of that anchor, which is
                    // world-verified to be the head's right.
                    x: p_rel[0],
                    y: p_rel[1],
                    // OpenXR right-handed -> Unity left-handed: negate Z.
                    z: -p_rel[2],
                },
                rotation: Vec4 {
                    x: -q_rel[0],
                    y: -q_rel[1],
                    z: q_rel[2],
                    w: q_rel[3],
                },
            },
            projection,
            occlusion_mesh_id: 0,
            // Separate textures: each pass owns its own image, slice 0.
            texture_array_slice: 0,
            // Normalised 0..1, verified against libXRSDKOpenVR.so's
            // SetupRenderPass, which writes the {0,0,1,1} constant here. In
            // pixels this is interpreted as an astronomically large viewport and
            // the whole eye render is distorted (wrong FOV / zoom).
            viewport_rect: Rectf {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
        };

        let cp = &mut d.culling_passes[eye];
        cp.device_anchor_to_culling_pose = rp.render_params[0].device_anchor_to_eye_pose;
        cp.projection = projection;
        cp.separation = 0.0625;
    }

    // Single-pass instanced: both eyes are two slices of ONE texture array, so
    // the whole frame is a single render pass with two render params that
    // differ only by `textureArraySlice`. Publishing two passes that both
    // point at that array with slice 0 makes Unity render the left slice only
    // and then read it back as "both eyes" - the right eye and the combined
    // view then show the left eye's image (or nothing).
    if eyes.array {
        let left = d.render_passes[0].render_params[0];
        let mut right = d.render_passes[1].render_params[0];
        right.texture_array_slice = 1;
        d.render_passes[0].render_params = [left, right];
        d.render_passes[0].render_params_count = 2;
        d.render_passes_count = 1;
    }
    d.mirror_blit_mode = MIRROR_BLIT_SIDE_BY_SIDE;

    trace_pop(
        n,
        if eyes.array {
            "1 render pass, 2 slices delivered"
        } else {
            "2 render passes delivered"
        },
    );
    SUBSYSTEM_SUCCESS
}

fn submit_impl() -> i32 {
    let handle = display_handle();
    let iface = iface();
    if !handle.is_null() && !iface.is_null() {
        // SAFETY: live interface stored in `register`.
        let vt = unsafe { &*(iface as *const DisplayVtable) };
        let (ids, array) = {
            let cache = EYE_TEXTURES.lock().unwrap_or_else(|e| e.into_inner());
            (cache.pass_ids(), cache.array)
        };
        if let (Some(query), Some(ids)) = (vt.query_texture, ids) {
            // Only the Vulkan backend reads Unity's eye texture through
            // `IUnityGraphicsVulkan`; calling `AccessTexture` on another
            // renderer walks state Unity never initialised.
            if crate::gfx::current_backend() != crate::gfx::Backend::Vulkan {
                crate::ffi::submit_frame();
                return SUBSYSTEM_SUCCESS;
            }
            for (eye, id) in ids.iter().enumerate() {
                let id = *id;
                let mut desc = RenderTextureDesc::default();
                // SAFETY: id came from CreateTexture on this handle.
                let code = unsafe { query(handle, id, &mut desc) };
                if code != SUBSYSTEM_SUCCESS || desc.color.is_null() {
                    log::warn!("[openxr-shim] XRDisplay: QueryTextureDesc({id}) failed: {code}");
                    continue;
                }
                // SAFETY: `desc.color` is the live native texture Unity rendered into.
                match unsafe { crate::unity_vulkan::access_texture(desc.color) } {
                    Some(img) => {
                        let n = SUB_CALLS.load(Ordering::Relaxed);
                        if n < 4 {
                            log::info!(
                                "[openxr-shim] submit #{n} eye {eye}: id={id} img={:p} fmt={} {}x{} layout={} usage=0x{:x} samples={}",
                                img.image, img.format, img.extent[0], img.extent[1],
                                img.layout, img.usage, img.samples
                            );
                        }
                        // Make the OpenXR swapchain use Unity's exact format so
                        // the blit is a same-format copy (it recreates lazily).
                        crate::live::set_swapchain_format(img.format);
                        crate::render_source::set_eye(
                            eye,
                            crate::render_source::EyeImage {
                                image: img.image as u64,
                                format: img.format,
                                layout: img.layout,
                                width: img.extent[0],
                                height: img.extent[1],
                                slice: if array { eye as u32 } else { 0 },
                            },
                        );
                    }
                    None => log::warn!("[openxr-shim] XRDisplay: AccessTexture(eye {eye}) failed"),
                }
            }
        }
    }

    // Never return failure here: Unity shuts the provider down if we do.
    let ok = crate::ffi::submit_frame();
    if !ok {
        let n = SUB_CALLS.load(Ordering::Relaxed);
        if n < 6 {
            log::warn!(
                "[openxr-shim] submit_frame failed: {}",
                crate::ffi::last_error_string().unwrap_or_else(|| "unknown".to_string())
            );
        }
    }
    SUBSYSTEM_SUCCESS
}

/// Display id Unity matches for `XRInputSubsystem`; Unity's own plugin registers
/// it as `"OpenXR Input"`.
pub const INPUT_ID: &str = "OpenXR Input";

extern "C" fn input_initialize(handle: *mut c_void, user: *mut c_void) -> i32 {
    // `handle` is Unity's `UnityXRInput*` subsystem object, NOT the
    // `IUnityXRInputInterface` function table: the interface comes from
    // `IUnityInterfaces::GetInterface` at plugin load (see `register_input`).
    // Treating the handle as the interface is what made every slot probe read
    // a C++ vtable and the provider registration a no-op.
    log::info!("[openxr-shim] XRInput provider: Initialize (handle={handle:p}, user={user:p})");
    // SAFETY: `handle` is Unity's live subsystem object for this session.
    match unsafe { crate::xr_input::start(handle) } {
        Ok(()) => log::info!("[openxr-shim] XRInput provider: callbacks installed"),
        Err(reason) => log::error!("[openxr-shim] XRInput provider: {reason}"),
    }
    SUBSYSTEM_SUCCESS
}

extern "C" fn input_start(handle: *mut c_void, _user: *mut c_void) -> i32 {
    log::info!("[openxr-shim] XRInput provider: Start (handle={handle:p})");
    crate::xr_input::ensure_connected();
    SUBSYSTEM_SUCCESS
}

extern "C" fn input_stop(handle: *mut c_void, _user: *mut c_void) {
    log::info!("[openxr-shim] XRInput provider: Stop (handle={handle:p})");
    crate::xr_input::disconnect_all();
}

extern "C" fn input_shutdown(_input: *mut c_void, _user: *mut c_void) {
    log::info!("[openxr-shim] XRInput provider: Shutdown");
    crate::xr_input::disconnect_all();
}

/// The input subsystem takes the same 40-byte `UnityLifecycleProvider` as the
/// display one: `userData` + Initialize/Start/Stop/Shutdown.
static INPUT_PROVIDER: DisplayProvider = DisplayProvider {
    user_data: std::ptr::null_mut(),
    initialize: Some(input_initialize),
    start: Some(input_start),
    stop: Some(input_stop),
    shutdown: Some(input_shutdown),
};

/// Register the input provider with Unity, exactly like the display one.
///
/// Without it `XRInputSubsystem` fails with `error: 1` and XR Management
/// abandons the OpenXR loader entirely, even when the display came up.
///
/// # Safety
/// `unity_interfaces` must be the pointer Unity passes to `UnityPluginLoad`.
pub unsafe fn register_input(unity_interfaces: *mut c_void) -> Result<(), String> {
    if unity_interfaces.is_null() {
        return Err("null IUnityInterfaces".to_string());
    }

    // SAFETY: Unity's live interface table.
    let iface = unsafe { fetch_interface(unity_interfaces, &GUID_XR_INPUT) };
    if iface.is_null() {
        return Err(format!(
            "IUnityXRInputInterface not returned for GUID {:016x}/{:016x}",
            guid_high(&GUID_XR_INPUT),
            guid_low(&GUID_XR_INPUT)
        ));
    }

    // SAFETY: slot 0 is `RegisterLifecycleProvider`, the same ABI verified for
    // the display interface (identical `UnityLifecycleProvider` layout).
    let register_fn: RegisterDisplayProviderFn =
        unsafe { std::mem::transmute(*(iface as *const *const c_void)) };

    let plugin = std::ffi::CString::new(PLUGIN_NAME).expect("no NUL in name");
    let input = std::ffi::CString::new(INPUT_ID).expect("no NUL in id");
    let provider = DisplayProvider {
        user_data: &INPUT_PROVIDER as *const DisplayProvider as *mut c_void,
        ..INPUT_PROVIDER
    };

    let code = unsafe { register_fn(plugin.as_ptr(), input.as_ptr(), &provider) };
    if code == SUBSYSTEM_SUCCESS {
        log::info!(
            "[openxr-shim] XRInput provider registered as \"{PLUGIN_NAME}\" / \"{INPUT_ID}\""
        );
        // Now that Unity accepted us, hand it the device callbacks: this is the
        // only place where the real `IUnityXRInputInterface*` exists.
        // SAFETY: `iface` is the live function table for this process.
        match unsafe { crate::xr_input::install(iface) } {
            Ok(()) => log::info!("[openxr-shim] XRInput: provider callbacks installed"),
            Err(reason) => log::error!("[openxr-shim] XRInput: {reason}"),
        }
        Ok(())
    } else {
        Err(format!(
            "RegisterInputProvider returned {code} for \"{PLUGIN_NAME}\" / \"{INPUT_ID}\""
        ))
    }
}

fn guid_high(g: &UnityInterfaceGuid) -> u64 {
    g.high
}

fn guid_low(g: &UnityInterfaceGuid) -> u64 {
    g.low
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- mirror blit layout --------------------------------------------------

    #[test]
    fn mirror_blit_params_match_the_header_layout() {
        assert_eq!(std::mem::size_of::<MirrorBlitParams>(), 40);
        let params = MirrorBlitParams {
            src_tex_id: 3,
            src_tex_array_slice: 1,
            src_x: 0.0,
            src_y: 0.0,
            src_w: 1.0,
            src_h: 1.0,
            dst_x: 0.25,
            dst_y: 0.0,
            dst_w: 0.5,
            dst_h: 1.0,
        };
        let bytes = params.as_bytes();
        assert_eq!(i32::from_ne_bytes(bytes[0..4].try_into().unwrap()), 3);
        assert_eq!(i32::from_ne_bytes(bytes[4..8].try_into().unwrap()), 1);
        assert_eq!(f32::from_ne_bytes(bytes[8..12].try_into().unwrap()), 0.0);
        assert_eq!(f32::from_ne_bytes(bytes[16..20].try_into().unwrap()), 1.0);
        assert_eq!(f32::from_ne_bytes(bytes[24..28].try_into().unwrap()), 0.25);
        assert_eq!(f32::from_ne_bytes(bytes[32..36].try_into().unwrap()), 0.5);
    }

    #[test]
    fn mirror_slot_fills_the_target_and_crops_the_eye() {
        // A 2:1 window over a 1:1 eye: the slot is filled edge to edge and the
        // source keeps its aspect, cropped vertically (half the image height).
        let fitted = fit_mirror_slot(Some((1000, 1000)), Some((2000, 1000)), (0.0, 0.0, 1.0, 1.0));
        assert!((fitted.dst_w - 1.0).abs() < 1e-6);
        assert!((fitted.dst_h - 1.0).abs() < 1e-6);
        assert!((fitted.dst_x - 0.0).abs() < 1e-6);
        assert!((fitted.dst_y - 0.0).abs() < 1e-6);
        assert!((fitted.src_x - 0.0).abs() < 1e-6);
        assert!((fitted.src_w - 1.0).abs() < 1e-6);
        assert!((fitted.src_h - 0.5).abs() < 1e-6);
        assert!((fitted.src_y - 0.25).abs() < 1e-6);
    }

    #[test]
    fn mirror_slot_crops_the_sides_when_the_target_is_narrower() {
        // A 1:2 window over a 1:1 eye keeps the full height and crops the sides.
        let fitted = fit_mirror_slot(Some((1000, 1000)), Some((1000, 2000)), (0.0, 0.0, 1.0, 1.0));
        assert!((fitted.src_h - 1.0).abs() < 1e-6);
        assert!((fitted.src_w - 0.5).abs() < 1e-6);
        assert!((fitted.src_x - 0.25).abs() < 1e-6);
        assert!((fitted.dst_w - 1.0).abs() < 1e-6);
    }

    // --- single-pass eye textures -------------------------------------------

    fn array_textures() -> EyeTextures {
        EyeTextures {
            ids: [Some(7), Some(7)],
            array: true,
            extent: Some((2048, 2048)),
        }
    }

    fn per_eye_textures() -> EyeTextures {
        EyeTextures {
            ids: [Some(1), Some(2)],
            array: false,
            extent: Some((2048, 2048)),
        }
    }

    #[test]
    fn array_passes_both_point_at_the_array() {
        // Both render params carry the array id; the slice is what differs.
        assert_eq!(array_textures().pass_ids(), Some([7, 7]));
    }

    #[test]
    fn per_eye_passes_keep_their_own_texture() {
        assert_eq!(per_eye_textures().pass_ids(), Some([1, 2]));
    }

    #[test]
    fn missing_texture_has_no_pass_ids() {
        let t = EyeTextures {
            ids: [Some(1), None],
            array: false,
            extent: Some((1, 1)),
        };
        assert_eq!(t.pass_ids(), None);
    }

    // --- projection convention ----------------------------------------------

    /// Project `p` (view space) and return normalised device coordinates,
    /// multiplying column-major the way a GPU does (`M * v`).
    fn project(m: &Matrix4x4, p: [f32; 3]) -> [f32; 3] {
        let v = [p[0], p[1], p[2], 1.0];
        let mut clip = [0.0f32; 4];
        for (row, out) in clip.iter_mut().enumerate() {
            for (col, c) in m.columns.iter().enumerate() {
                *out += [c.x, c.y, c.z, c.w][row] * v[col];
            }
        }
        [clip[0] / clip[3], clip[1] / clip[3], clip[2] / clip[3]]
    }

    #[test]
    fn projection_is_symmetric_when_the_frustum_is() {
        // 90 degrees each way: the frustum edges must land on the clip edges.
        let m = projection_from_half_angles([-0.7854, 0.7854, 0.7854, -0.7854]);
        assert!((project(&m, [1.0, 0.0, -1.0])[0] - 1.0).abs() < 1e-4);
        assert!((project(&m, [-1.0, 0.0, -1.0])[0] + 1.0).abs() < 1e-4);
        assert!((project(&m, [0.0, 1.0, -1.0])[1] - 1.0).abs() < 1e-4);
        assert!((project(&m, [0.0, -1.0, -1.0])[1] + 1.0).abs() < 1e-4);
        // Straight ahead maps to the centre of the viewport, at depth 0.
        let c = project(&m, [0.0, 0.0, -1.0]);
        assert!(c[0].abs() < 1e-6 && c[1].abs() < 1e-6);
    }

    #[test]
    fn projection_is_symmetric_so_unity_adds_its_own_eye_offset() {
        // The asymmetric tangents of a real eye (from the Editor log).
        let fov = [-0.942f32, 0.698, 0.733, -0.942];
        let m = projection_from_half_angles(fov);
        // The matrix must NOT carry an off-centre term: Unity composes the eye
        // projection as `deviceAnchorToEyePose * this`, adding its own per-eye
        // offset. A non-zero third column here would be applied on top of it,
        // identically for both eyes, and the right eye would lose convergence.
        assert_eq!(m.columns[2].x, 0.0);
        assert_eq!(m.columns[2].y, 0.0);
        // The frustum size still comes from the eye's full angular width.
        let tan_width = fov[1].tan() - fov[0].tan();
        assert!((m.columns[0].x - 2.0 / tan_width).abs() < 1e-6);
    }

    #[test]
    fn projection_uses_a_zero_to_one_depth_range() {
        let m = projection_from_half_angles([-0.5, 0.5, 0.5, -0.5]);
        // Vulkan clip depth (0 at the near plane, 1 at the far one): the
        // opposite of OpenGL's -1..1. A tiny constant keeps the far plane
        // finite instead of pushing it to `-> 0` forever.
        let near = project(&m, [0.0, 0.0, -0.001])[2];
        let far = project(&m, [0.0, 0.0, -1e6])[2];
        assert!(
            (-0.01..0.01).contains(&near),
            "near depth should be 0, got {near}"
        );
        assert!(far > 0.99 && far < 1.01, "far depth should be 1, got {far}");
        assert!(far > near, "depth must increase away from the eye");
    }

    #[test]
    fn stereo_half_angles_keep_each_eyes_horizontal_asymmetry() {
        let left = half_angles_for_view([-0.9425, 0.6981, 0.7330, -0.9425]);
        let right = half_angles_for_view([-0.6981, 0.9425, 0.7330, -0.9425]);

        assert!(left.left.abs() > left.right.abs());
        assert!(right.right.abs() > right.left.abs());
        assert!(left.left < 0.0 && left.right > 0.0);
        assert!(right.left < 0.0 && right.right > 0.0);
    }

    #[test]
    fn degenerate_fov_does_not_divide_by_zero() {
        let m = projection_from_half_angles([0.0, 0.0, 0.0, 0.0]);
        let c = project(&m, [1.0, 1.0, -1.0]);
        assert!(c.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn provider_layout_is_five_pointers() {
        // Matches the 40 bytes zeroed by the OpenVR registration routine.
        assert_eq!(std::mem::size_of::<DisplayProvider>(), 40);
        assert_eq!(std::mem::size_of::<usize>(), 8);
    }

    #[test]
    fn identity_matches_unity_own_registration() {
        // Unity's `Load_Display` registers "OpenXR XR Plugin" / "OpenXR Display"
        // (read from libUnityOpenXR.so); the display id must also be the one the
        // managed descriptor uses.
        assert_eq!(PLUGIN_NAME, "OpenXR XR Plugin");
        assert_eq!(DISPLAY_ID, "OpenXR Display");
    }

    #[test]
    fn null_interfaces_is_reported_not_panicked() {
        let err = unsafe { register(std::ptr::null_mut()) }.unwrap_err();
        assert!(err.contains("null"));
        assert!(registration_error().is_some());
    }

    #[test]
    fn callbacks_track_the_display_handle() {
        on_initialize(0x1234 as *mut c_void, std::ptr::null_mut());
        assert_eq!(display_handle(), 0x1234 as *mut c_void);
        on_shutdown(std::ptr::null_mut(), std::ptr::null_mut());
        assert!(display_handle().is_null());
    }

    #[test]
    fn frame_desc_layout_matches_unity_header() {
        // Verified against libXRSDKOpenVR.so: renderPassesCount is at 0x580.
        assert_eq!(std::mem::size_of::<Pose>(), 28);
        assert_eq!(std::mem::size_of::<Projection>(), 68);
        assert_eq!(std::mem::size_of::<RenderParams>(), 120);
        assert_eq!(std::mem::size_of::<RenderPass>(), 252);
        assert_eq!(std::mem::size_of::<CullingPass>(), 100);
        assert_eq!(std::mem::size_of::<NextFrameDesc>(), 1416);
        assert_eq!(
            std::mem::offset_of!(NextFrameDesc, render_passes_count),
            0x580
        );
    }

    #[test]
    fn texture_and_hint_layouts_match_unity_header() {
        assert_eq!(std::mem::size_of::<RenderTextureDesc>(), 48);
        assert_eq!(std::mem::size_of::<MainThreadProvider>(), 24);
        assert_eq!(std::mem::size_of::<GfxThreadProvider>(), 48);
        assert_eq!(std::mem::size_of::<FrameSetupHints>(), 88);
        assert_eq!(std::mem::offset_of!(FrameSetupHints, changed_flags), 0x50);
        assert_eq!(std::mem::size_of::<MirrorViewBlitInfo>(), 16);
    }
}

#[cfg(test)]
mod frame_desc_size {
    use super::*;

    #[test]
    fn next_frame_desc_is_1416_bytes() {
        assert_eq!(std::mem::size_of::<NextFrameDesc>(), 1416);
    }
}
