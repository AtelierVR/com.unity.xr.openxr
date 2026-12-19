//! `NativeConfig_*` — configuration plumbing handed to us by C# before the
//! OpenXR instance exists. These all live in `ShimState`; none of them talk to
//! the OpenXR runtime directly.

use std::ffi::{c_char, c_void, CString};
use std::os::raw::c_int;

use crate::state::{cstr, set_error, state, ReceiveNativeEvent};

#[no_mangle]
pub extern "C" fn NativeConfig_SetCallbacks(cb: Option<ReceiveNativeEvent>) {
    state().receive_native_event = cb;
    crate::ffi::flush_events();
}

#[no_mangle]
/// # Safety
/// FFI entry point: pointer arguments must be null or valid for the
/// lifetime of the call, as documented by Unity's native contract.
pub unsafe extern "C" fn NativeConfig_SetApplicationInfo(
    application_name: *const c_char,
    application_version: *const c_char,
    _application_version_hash: u32,
    engine_version: *const c_char,
) {
    let mut s = state();
    if let Some(v) = cstr(application_name) {
        s.app_name = v.to_owned();
    }
    if let Some(v) = cstr(application_version) {
        s.app_version = v.to_owned();
    }
    if let Some(v) = cstr(engine_version) {
        s.engine_version = v.to_owned();
    }
}

/// Unity hands us a function pointer that behaves like `xrGetInstanceProcAddr`.
/// The C++ implementation stores it and uses it for every later call; we do the
/// same, but keep it opaque so features can chain through it.
#[no_mangle]
/// # Safety
/// FFI entry point: pointer arguments must be null or valid for the
/// lifetime of the call, as documented by Unity's native contract.
pub unsafe extern "C" fn NativeConfig_GetProcAddressPtr(loader_default: bool) -> *const c_void {
    if loader_default {
        return crate::loader::loader_proc_addr();
    }
    state()
        .unity_proc_addr
        .unwrap_or_else(crate::loader::loader_proc_addr)
}

#[no_mangle]
/// # Safety
/// FFI entry point: pointer arguments must be null or valid for the
/// lifetime of the call, as documented by Unity's native contract.
pub unsafe extern "C" fn NativeConfig_SetProcAddressPtrAndLoadStage1(func: *const c_void) {
    state().unity_proc_addr = if func.is_null() { None } else { Some(func) };
    log::debug!("[openxr-shim] captured Unity xrGetInstanceProcAddr = {func:p}");
}

#[no_mangle]
/// # Safety
/// FFI entry point: pointer arguments must be null or valid for the
/// lifetime of the call, as documented by Unity's native contract.
pub unsafe extern "C" fn NativeConfig_GetAPIVersion(major: *mut u32, minor: *mut u32, patch: *mut u32) {
    let (a, b, c) = state().api_version;
    unsafe {
        if !major.is_null() {
            *major = a;
        }
        if !minor.is_null() {
            *minor = b;
        }
        if !patch.is_null() {
            *patch = c;
        }
    }
}

#[no_mangle]
pub extern "C" fn NativeConfig_GetFormFactor() -> c_int {
    state().form_factor
}

#[no_mangle]
pub extern "C" fn NativeConfig_SetFormFactor(v: c_int) {
    state().form_factor = v;
}

#[no_mangle]
pub extern "C" fn NativeConfig_GetViewConfigurationType() -> c_int {
    state().view_configuration_type
}

#[no_mangle]
pub extern "C" fn NativeConfig_SetViewConfigurationType(v: c_int) {
    state().view_configuration_type = v;
}

#[no_mangle]
pub extern "C" fn NativeConfig_GetEnvironmentBlendMode() -> c_int {
    state().environment_blend_mode
}

#[no_mangle]
pub extern "C" fn NativeConfig_SetEnvironmentBlendMode(v: c_int) {
    state().environment_blend_mode = v;
}

#[no_mangle]
pub extern "C" fn NativeConfig_GetViewTypeFromRenderIndex(index: u32) -> c_int {
    // 0 => left eye, 1 => right eye for PRIMARY_STEREO.
    (index as c_int).min(1)
}

// NativeConfig_GetRuntimeName lives in `ffi.rs` (live runtime-backed).

#[no_mangle]
pub extern "C" fn NativeConfig_GetRuntimeVersion() -> u64 {
    state().runtime_version
}

#[no_mangle]
pub extern "C" fn NativeConfig_GetPluginVersion() -> *const c_char {
    thread_local! {
        static VERSION: std::cell::RefCell<CString> = std::cell::RefCell::new(CString::default());
    }
    let v = state().plugin_version.clone();
    VERSION.with(|slot| {
        *slot.borrow_mut() = CString::new(v).unwrap_or_default();
        slot.borrow().as_ptr()
    })
}

#[no_mangle]
pub extern "C" fn NativeConfig_IsSessionFocused() -> bool {
    state().is_session_focused
}

#[no_mangle]
pub extern "C" fn NativeConfig_GetUserPresence() -> bool {
    state().is_session_focused
}

#[no_mangle]
pub extern "C" fn NativeConfig_GetAllowRecentering() -> bool {
    true
}

#[no_mangle]
pub extern "C" fn NativeConfig_SetAllowRecentering(_v: bool) {}

#[no_mangle]
pub extern "C" fn NativeConfig_GetFloorOffsetHeight() -> f32 {
    0.0
}

#[no_mangle]
pub extern "C" fn NativeConfig_RegenerateTrackingOrigin() {
    // No-op: tracking origin is derived from the reference space, which the
    // session layer owns.
}

#[no_mangle]
pub extern "C" fn NativeConfig_SetSpaceWarpRightHandedNDC(_v: bool) {}

#[no_mangle]
pub extern "C" fn NativeConfig_SetSkipFDMForFinalPasses(_v: bool) {}

#[no_mangle]
pub extern "C" fn NativeConfig_SetEnabledApiLayers(_layers: *const c_char) {
    // API layers are an optional debug feature; accept and ignore.
}

#[no_mangle]
pub extern "C" fn NativeConfig_SetCallbacksOrLog(_cb: Option<ReceiveNativeEvent>) {}

// Keep a symbol for the error string used by session_GetLastError.
pub fn last_error_message() -> CString {
    state()
        .last_error
        .clone()
        .unwrap_or_else(|| CString::new("").unwrap())
}

pub fn record_error(msg: &str) {
    set_error(msg);
}
