//! Entry points Unity's C# layer P/Invokes but that we had not declared yet.
//!
//! `OpenXRLoaderBase.InitializeInternal` calls a long chain of
//! `NativeConfig_*` functions before anything else can happen. A single missing
//! symbol aborts initialisation with `EntryPointNotFoundException`, which is
//! what happened with `NativeConfig_SetSymmetricProjection`.
//!
//! These are therefore **state**, not stubs: each setter remembers its value and
//! each getter returns it, so Unity reads back what it wrote (its option UI and
//! its render path both depend on that round-trip). Only the genuinely
//! unimplementable features (mock runtime, Android-only helpers) are inert.
//!
//! Signatures come from `Runtime/Settings/OpenXRRenderSettings.cs` and
//! `Runtime/input/OpenXRInput.cs`.

use std::ffi::{c_char, c_void};
use std::sync::Mutex;

/// Render modes Unity can request (`OpenXRRenderSettings.RenderMode`).
pub const RENDER_MODE_SINGLE_PASS_INSTANCED: i32 = 1;
pub const RENDER_MODE_MULTIVIEW: i32 = 2;

/// Native config Unity sets before creating a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeConfigState {
    pub render_mode: i32,
    pub latency_optimization: i32,
    pub depth_submission_mode: i32,
    pub space_warp_motion_vector_texture_format: i32,
    pub symmetric_projection: bool,
    pub multiview_render_regions_optimization_mode: i32,
    pub optimize_buffer_discards: bool,
    pub use_openxr_predicted_time: bool,
    /// Colour submission modes, in Unity's priority order.
    pub color_submission_modes: Vec<i32>,
    /// `OculusFoveation` backend selection.
    pub foveation_api: i32,
    pub foveation_has_eye_tracking_permissions: bool,
}

impl Default for NativeConfigState {
    fn default() -> Self {
        Self {
            // Unity's own defaults, so getters agree before any setter runs.
            render_mode: RENDER_MODE_SINGLE_PASS_INSTANCED,
            latency_optimization: 0,
            depth_submission_mode: 0,
            space_warp_motion_vector_texture_format: 0,
            symmetric_projection: false,
            multiview_render_regions_optimization_mode: 0,
            optimize_buffer_discards: false,
            use_openxr_predicted_time: false,
            color_submission_modes: Vec::new(),
            foveation_api: 0,
            foveation_has_eye_tracking_permissions: false,
        }
    }
}

static CONFIG: Mutex<Option<NativeConfigState>> = Mutex::new(None);

fn with_config<R>(f: impl FnOnce(&mut NativeConfigState) -> R) -> R {
    let mut guard = CONFIG.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(NativeConfigState::default))
}

/// Current configuration (diagnostics / tests).
pub fn snapshot() -> NativeConfigState {
    with_config(|c| c.clone())
}

/// Reset to defaults (session teardown / tests).
pub fn reset() {
    with_config(|c| *c = NativeConfigState::default());
}

// --- Render settings -------------------------------------------------------

#[no_mangle]
pub extern "C" fn NativeConfig_SetRenderMode(render_mode: i32) {
    with_config(|c| c.render_mode = render_mode);
}

#[no_mangle]
pub extern "C" fn NativeConfig_GetRenderMode() -> i32 {
    with_config(|c| c.render_mode)
}

#[no_mangle]
pub extern "C" fn NativeConfig_SetLatencyOptimization(value: i32) {
    with_config(|c| c.latency_optimization = value);
}

#[no_mangle]
pub extern "C" fn NativeConfig_GetLatencyOptimization() -> i32 {
    with_config(|c| c.latency_optimization)
}

#[no_mangle]
pub extern "C" fn NativeConfig_SetDepthSubmissionMode(value: i32) {
    with_config(|c| c.depth_submission_mode = value);
}

#[no_mangle]
pub extern "C" fn NativeConfig_GetDepthSubmissionMode() -> i32 {
    with_config(|c| c.depth_submission_mode)
}

#[no_mangle]
pub extern "C" fn NativeConfig_SetSpaceWarpMotionVectorTextureFormat(value: i32) {
    with_config(|c| c.space_warp_motion_vector_texture_format = value);
}

#[no_mangle]
pub extern "C" fn NativeConfig_GetSpaceWarpMotionVectorTextureFormat() -> i32 {
    with_config(|c| c.space_warp_motion_vector_texture_format)
}

#[no_mangle]
pub extern "C" fn NativeConfig_SetSymmetricProjection(enabled: bool) {
    with_config(|c| c.symmetric_projection = enabled);
}

#[no_mangle]
pub extern "C" fn NativeConfig_SetMultiviewRenderRegionsOptimizationMode(mode: i32) {
    with_config(|c| c.multiview_render_regions_optimization_mode = mode);
}

#[no_mangle]
pub extern "C" fn NativeConfig_SetOptimizeBufferDiscards(enabled: bool) {
    with_config(|c| c.optimize_buffer_discards = enabled);
}

#[no_mangle]
pub extern "C" fn NativeConfig_SetUseOpenXRPredictedTime(enabled: bool) {
    with_config(|c| c.use_openxr_predicted_time = enabled);
}

#[no_mangle]
pub extern "C" fn NativeConfig_GetUseOpenXRPredictedTime() -> bool {
    with_config(|c| c.use_openxr_predicted_time)
}

/// On Linux we drive the modern display path, never the legacy one.
#[no_mangle]
pub extern "C" fn NativeConfig_GetIsUsingLegacyXRDisplay() -> bool {
    false
}

// --- Colour submission modes ----------------------------------------------

#[no_mangle]
pub extern "C" fn NativeConfig_SetColorSubmissionMode(value: i32) {
    with_config(|c| c.color_submission_modes = vec![value]);
}

/// `colorSubmissionMode` is an array of `int` with `arraySize` entries.
///
/// # Safety
/// `modes` must point to `array_size` readable `i32`, or be null with size 0.
#[no_mangle]
pub unsafe extern "C" fn NativeConfig_SetColorSubmissionModes(
    modes: *const i32,
    array_size: i32,
) {
    if array_size <= 0 || modes.is_null() {
        with_config(|c| c.color_submission_modes.clear());
        return;
    }
    let slice = unsafe { std::slice::from_raw_parts(modes, array_size as usize) };
    let values = slice.to_vec();
    with_config(|c| c.color_submission_modes = values);
}

/// Fill `out` with the stored modes, returning how many were written.
///
/// # Safety
/// `out` must point to `array_size` writable `i32`, or be null with size 0.
#[no_mangle]
pub unsafe extern "C" fn NativeConfig_GetColorSubmissionModes(
    out: *mut i32,
    array_size: i32,
) -> i32 {
    let modes = with_config(|c| c.color_submission_modes.clone());
    if out.is_null() || array_size <= 0 {
        return 0;
    }
    let count = modes.len().min(array_size as usize);
    let dst = unsafe { std::slice::from_raw_parts_mut(out, count) };
    dst.copy_from_slice(&modes[..count]);
    count as i32
}

// --- Oculus foveation ------------------------------------------------------

#[no_mangle]
pub extern "C" fn OculusFoveation_SetUsedApi(api: i32) {
    with_config(|c| c.foveation_api = api);
}

#[no_mangle]
pub extern "C" fn OculusFoveation_GetUsedApi() -> i32 {
    with_config(|c| c.foveation_api)
}

#[no_mangle]
pub extern "C" fn OculusFoveation_SetHasEyeTrackingPermissions(enabled: bool) {
    with_config(|c| c.foveation_has_eye_tracking_permissions = enabled);
}

// --- Runtime debugger ------------------------------------------------------

/// Runtime debugger hook: we expose no proc-addr interceptor.
#[no_mangle]
pub extern "C" fn HookXrInstanceProcAddr(
    _instance: *mut c_void,
    _addr: *mut c_void,
    _out: *mut c_void,
) {
}

#[no_mangle]
pub extern "C" fn StartDataAccess() {}

// --- Input provider --------------------------------------------------------
//
// Unity's input subsystem builds its whole action graph through these. They
// must answer coherently: an id of 0 means "failed", so every successful
// allocation returns a fresh non-zero id.

static NEXT_INPUT_ID: Mutex<u64> = Mutex::new(1);

fn next_id() -> u64 {
    let mut g = NEXT_INPUT_ID.lock().unwrap_or_else(|e| e.into_inner());
    let id = *g;
    *g += 1;
    id
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_CreateActionSet(
    _name: *const c_char,
    _localized_name: *const c_char,
    _guid: *const c_void,
) -> u64 {
    next_id()
}

/// # Safety
/// All pointer arguments must be null or valid C strings / arrays as Unity passes.
#[no_mangle]
pub unsafe extern "C" fn OpenXRInputProvider_CreateAction(
    _action_set_id: u64,
    _name: *const c_char,
    _localized_name: *const c_char,
    _action_type: u32,
    _guid: *const c_void,
    _user_paths: *const *const c_char,
    _user_path_count: u32,
    _is_additive: bool,
    _usages: *const *const c_char,
    _usage_count: u32,
) -> u64 {
    next_id()
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_AttachActionSets() -> bool {
    // The action graph "attaches" once a session exists.
    crate::ffi::has_session()
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_RegisterDeviceDefinition(
    _user_path: *const c_char,
    _interaction_profile: *const c_char,
    _is_additive: bool,
    _characteristics: u32,
    _name: *const c_char,
    _manufacturer: *const c_char,
    _serial_number: *const c_char,
) -> u64 {
    next_id()
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_GetDeviceId(
    _characteristics: u32,
    _name: *const c_char,
) -> u32 {
    // 0 = not found; Unity falls back to its own enumeration.
    0
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_GetActionIsActive(
    _device_id: u32,
    _name: *const c_char,
) -> bool {
    false
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_GetActionIsActiveNoISX(
    _device_id: u32,
    _name: *const c_char,
) -> bool {
    false
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_GetActionIdByControl(
    _device_id: u32,
    _control: *const c_char,
) -> u64 {
    0
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_GetActionIdByUsageName(
    _device_id: u32,
    _usage: *const c_char,
) -> u64 {
    0
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_TryGetInputSourceName(
    _device_id: u32,
    _out: *mut *const c_char,
) -> bool {
    false
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_SuggestBindings(
    _interaction_profile: *const c_char,
    _bindings: *const c_void,
    _count: u32,
) -> bool {
    true
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_SendHapticImpulse(
    _device_id: u32,
    _channel: u32,
    _amplitude: f32,
    _duration: f32,
) -> bool {
    false
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_SendHapticImpulseNoISX(
    _device_id: u32,
    _channel: u32,
    _amplitude: f32,
    _duration: f32,
) -> bool {
    false
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_StopHaptics(_device_id: u32) {}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_StopHapticsNoISX(_device_id: u32) {}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_SetDpadBindingCustomValues(
    _device_id: u32,
    _values: *const f32,
) {
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_TrySetControllerLateLatchAction(
    _device_id: u32,
    _action_id: u64,
) -> bool {
    false
}

// --- Conformance automation (test-only helpers) ----------------------------

#[no_mangle]
pub extern "C" fn script_initialize() {}

#[no_mangle]
pub extern "C" fn script_xrSetInputDeviceActiveEXT(
    _session: u64,
    _path: u64,
    _active: bool,
) -> i32 {
    0
}

#[no_mangle]
pub extern "C" fn script_xrSetInputDeviceLocationEXT(
    _session: u64,
    _path: u64,
    _space: u64,
    _pose: *const c_void,
) -> i32 {
    0
}

#[no_mangle]
pub extern "C" fn script_xrSetInputDeviceStateBoolEXT(
    _session: u64,
    _path: u64,
    _state: bool,
) -> i32 {
    0
}

#[no_mangle]
pub extern "C" fn script_xrSetInputDeviceStateFloatEXT(
    _session: u64,
    _path: u64,
    _state: f32,
) -> i32 {
    0
}

#[no_mangle]
pub extern "C" fn script_xrSetInputDeviceStateVector2fEXT(
    _session: u64,
    _path: u64,
    _x: f32,
    _y: f32,
) -> i32 {
    0
}

#[no_mangle]
pub extern "C" fn script_xrSetInputDeviceVelocityUNITY(
    _session: u64,
    _path: u64,
    _linear: *const c_void,
    _angular: *const c_void,
) -> i32 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard() -> std::sync::MutexGuard<'static, ()> {
        // Config is process-global; serialise the tests.
        static LOCK: Mutex<()> = Mutex::new(());
        let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset();
        g
    }

    #[test]
    fn render_mode_roundtrips() {
        let _g = guard();
        NativeConfig_SetRenderMode(RENDER_MODE_MULTIVIEW);
        assert_eq!(NativeConfig_GetRenderMode(), RENDER_MODE_MULTIVIEW);
    }

    #[test]
    fn default_render_mode_is_single_pass_instanced() {
        let _g = guard();
        assert_eq!(NativeConfig_GetRenderMode(), RENDER_MODE_SINGLE_PASS_INSTANCED);
    }

    #[test]
    fn symmetric_projection_setter_is_accepted() {
        // This is the exact call that used to throw EntryPointNotFoundException.
        let _g = guard();
        NativeConfig_SetSymmetricProjection(true);
        assert!(snapshot().symmetric_projection);
        NativeConfig_SetSymmetricProjection(false);
        assert!(!snapshot().symmetric_projection);
    }

    #[test]
    fn bool_getters_roundtrip() {
        let _g = guard();
        NativeConfig_SetUseOpenXRPredictedTime(true);
        assert!(NativeConfig_GetUseOpenXRPredictedTime());
        NativeConfig_SetOptimizeBufferDiscards(true);
        assert!(snapshot().optimize_buffer_discards);
    }

    #[test]
    fn int_settings_roundtrip() {
        let _g = guard();
        NativeConfig_SetLatencyOptimization(3);
        NativeConfig_SetDepthSubmissionMode(2);
        NativeConfig_SetSpaceWarpMotionVectorTextureFormat(1);
        NativeConfig_SetMultiviewRenderRegionsOptimizationMode(4);
        assert_eq!(NativeConfig_GetLatencyOptimization(), 3);
        assert_eq!(NativeConfig_GetDepthSubmissionMode(), 2);
        assert_eq!(NativeConfig_GetSpaceWarpMotionVectorTextureFormat(), 1);
        assert_eq!(snapshot().multiview_render_regions_optimization_mode, 4);
    }

    #[test]
    fn legacy_display_is_never_used() {
        let _g = guard();
        assert!(!NativeConfig_GetIsUsingLegacyXRDisplay());
    }

    #[test]
    fn color_submission_modes_roundtrip() {
        let _g = guard();
        let input = [1, 2, 3];
        unsafe { NativeConfig_SetColorSubmissionModes(input.as_ptr(), 3) };
        let mut out = [0i32; 4];
        let n = unsafe { NativeConfig_GetColorSubmissionModes(out.as_mut_ptr(), 4) };
        assert_eq!(n, 3);
        assert_eq!(&out[..3], &input);
    }

    #[test]
    fn color_submission_modes_truncate_to_capacity() {
        let _g = guard();
        let input = [7, 8, 9];
        unsafe { NativeConfig_SetColorSubmissionModes(input.as_ptr(), 3) };
        let mut out = [0i32; 1];
        let n = unsafe { NativeConfig_GetColorSubmissionModes(out.as_mut_ptr(), 1) };
        assert_eq!(n, 1);
        assert_eq!(out[0], 7);
    }

    #[test]
    fn color_submission_modes_null_is_safe() {
        let _g = guard();
        unsafe {
            NativeConfig_SetColorSubmissionModes(std::ptr::null(), 0);
            let n = NativeConfig_GetColorSubmissionModes(std::ptr::null_mut(), 0);
            assert_eq!(n, 0);
        }
        assert!(snapshot().color_submission_modes.is_empty());
    }

    #[test]
    fn foveation_api_roundtrips() {
        let _g = guard();
        OculusFoveation_SetUsedApi(2);
        assert_eq!(OculusFoveation_GetUsedApi(), 2);
    }

    #[test]
    fn input_ids_are_non_zero_and_unique() {
        let ids: Vec<u64> = (0..200)
            .map(|_| unsafe {
                OpenXRInputProvider_CreateAction(
                    1,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    false,
                    std::ptr::null(),
                    0,
                )
            })
            .collect();
        assert!(ids.iter().all(|&id| id != 0), "0 means failure to Unity");
        let unique: std::collections::BTreeSet<u64> = ids.iter().copied().collect();
        assert_eq!(unique.len(), ids.len());
    }

    #[test]
    fn action_sets_get_distinct_ids() {
        let a = OpenXRInputProvider_CreateActionSet(std::ptr::null(), std::ptr::null(), std::ptr::null());
        let b = OpenXRInputProvider_CreateActionSet(std::ptr::null(), std::ptr::null(), std::ptr::null());
        assert_ne!(a, b);
        assert_ne!(a, 0);
    }

    #[test]
    fn reset_restores_defaults() {
        let _g = guard();
        NativeConfig_SetRenderMode(RENDER_MODE_MULTIVIEW);
        reset();
        assert_eq!(NativeConfig_GetRenderMode(), RENDER_MODE_SINGLE_PASS_INSTANCED);
    }
}
