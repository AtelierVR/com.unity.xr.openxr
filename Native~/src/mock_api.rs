//! Mock runtime + test-tooling entry points.
//!
//! Unity's `MockRuntime.cs` P/Invokes these, but the mock runtime is a test
//! fixture. Returning neutral values keeps the binding resolvable without
//! pretending a mock session exists.

use std::ffi::{c_char, c_void};

#[no_mangle]
pub extern "C" fn MockRuntime_HookCreateInstance(_f: usize) -> usize {
    0usize
}

#[no_mangle]
pub extern "C" fn MockRuntime_SetKeepFunctionCallbacks(_a: i32, _b: i32, _c: f32, _d: f32, _e: f32, _f: f32) {}

#[no_mangle]
pub extern "C" fn MockRuntime_SetViewState(_a: i32, _b: u64) {}

#[no_mangle]
pub extern "C" fn MockRuntime_SetReferenceSpace(_a: i32, _x: f32, _y: f32, _z: f32, _qx: f32, _qy: f32, _qz: f32, _qw: f32) {}

#[no_mangle]
pub extern "C" fn MockRuntime_SetActionSpace(_action: u64, _x: f32, _y: f32, _z: f32, _qx: f32, _qy: f32, _qz: f32, _qw: f32, _loc: i32) {}

#[no_mangle]
pub extern "C" fn MockRuntime_RegisterScriptEventCallback(_cb: usize) -> i64 {
    0i64
}

#[no_mangle]
pub extern "C" fn MockRuntime_TransitionToState(_state: i32) -> i32 {
    0i32
}

#[no_mangle]
pub extern "C" fn MockRuntime_RequestExitSession() {}

#[no_mangle]
pub extern "C" fn MockRuntime_CauseInstanceLoss() {}

#[no_mangle]
pub extern "C" fn MockRuntime_CauseUserPresenceChange(_present: bool) {}

#[no_mangle]
pub extern "C" fn MockRuntime_CauseRecommendedResolutionChangedEvent(_w: u32, _h: u32) {}

#[no_mangle]
pub extern "C" fn MockRuntime_SetReferenceSpaceBounds(_space: i32, _x: f32, _y: f32) {}

#[no_mangle]
pub extern "C" fn MockRuntime_GetEndFrameStats(_primary: *mut i32, _secondary: *mut i32) {}

#[no_mangle]
pub extern "C" fn MockRuntime_ActivateSecondaryView(_before: usize, _after: usize) {}

#[no_mangle]
pub extern "C" fn MockRuntime_MetaPerformanceMetrics_SeedCounterOnce_Float(_path: *const c_char, _v: f32, _unit: u32) {}

#[no_mangle]
pub extern "C" fn MockRuntime_PerformanceSettings_CauseNotification(_d: i32, _sd: i32, _l: i32, _v: f32) {}

#[no_mangle]
pub extern "C" fn MockRuntime_PerformanceSettings_GetPerformanceLevelHint(_d: i32) -> i32 {
    0i32
}

#[no_mangle]
pub extern "C" fn MockRuntime_AndroidEnumerateSystemExtensionProperties_SetSystemExtensionEnabled(_thread: u32) -> bool {
    false
}

#[no_mangle]
pub extern "C" fn MockRuntime_GetRegisteredAndroidThreadsCount() -> u64 {
    0u64
}

#[no_mangle]
pub extern "C" fn MockRuntimeTestApi_AddSupportedExtension(_name: *const c_char) {}

#[no_mangle]
pub extern "C" fn MockRuntimeTestApi_Cleanup() {}

#[no_mangle]
pub extern "C" fn MockRuntimeTestApi_EnqueueMockEventData(_data: *const c_void) {}

#[no_mangle]
pub extern "C" fn MockRuntimeTestApi_InstallGetInstanceProcAddrInterceptor(_f: usize) -> i32 {
    0i32
}

#[no_mangle]
pub extern "C" fn MockRuntimeTestApi_SetFunctionForInterceptor(_name: *const c_char, _f: usize) {}

#[no_mangle]
pub extern "C" fn MockRuntimeTestApi_SetSysPropertiesFunctionForXrStructureType(_ty: i32, _f: usize) {}

#[no_mangle]
pub extern "C" fn MockRuntime_GetSessionState() -> i32 {
    0i32
}

#[no_mangle]
pub extern "C" fn MockRuntime_ChangeRecommendedResolution(_w: u32, _h: u32) {}

#[no_mangle]
pub extern "C" fn MockRuntime_IsAndroidThreadTypeRegistered(_t: u32) -> bool {
    false
}

#[no_mangle]
pub extern "C" fn MockRuntime_RegisterFunctionCallbacks(_a: usize, _b: usize) {}

#[no_mangle]
pub extern "C" fn MockRuntime_SetView(
    _ty: i32,
    _index: i32,
    _px: f32, _py: f32, _pz: f32,
    _qx: f32, _qy: f32, _qz: f32, _qw: f32,
    _fl: f32, _fr: f32, _fu: f32, _fd: f32,
) {}
