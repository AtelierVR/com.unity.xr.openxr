//! `stubs` — the remaining Unity entry points.
//!
//! Every function here is a *deliberate* no-op with the exact C signature Unity
//! expects, so `dlopen` + `dlsym` never fail and P/Invoke never throws
//! `EntryPointNotFoundException`. Behaviour lives in the modules that own it.
//!
//! Layout/convention for the ones that return structs by value: Unity marshals
//! them as plain C structs, so returning zeroed values is always safe.

#![allow(clippy::too_many_arguments)]
#![allow(unused_variables)]

use std::ffi::{c_char, c_void};
use std::os::raw::c_int;

macro_rules! stub_void {
    ($($name:ident),* $(,)?) => {
        $(#[no_mangle] pub extern "C" fn $name() { crate::state::log_unimplemented(stringify!($name)); })*
    };
}

// --- Diagnostics ------------------------------------------------------------

stub_void!(DiagnosticReport_StartReport);
stub_void!(DiagnosticReport_ReleaseReport);
stub_void!(DiagnosticReport_DumpReport);
stub_void!(DiagnosticReport_DumpReportWithReason);
#[no_mangle]
pub extern "C" fn DiagnosticReport_GenerateReport() -> *const c_char {
    std::ptr::null()
}
#[no_mangle]
pub extern "C" fn DiagnosticReport_GetSection(_index: u32) -> *const c_char {
    std::ptr::null()
}
#[no_mangle]
pub extern "C" fn DiagnosticReport_AddSectionEntry(
    _section: *const c_char,
    _entry: *const c_char,
) {
}
#[no_mangle]
pub extern "C" fn DiagnosticReport_AddSectionBreak(_section: *const c_char) {}
#[no_mangle]
pub extern "C" fn DiagnosticReport_AddEventEntry(_event: *const c_char) {}

// --- Debug utils ------------------------------------------------------------

#[no_mangle]
pub extern "C" fn DebugUtils_SetConfig(_enabled: bool) {}
#[no_mangle]
pub extern "C" fn DebugUtils_SetCallback(_cb: *const c_void) {}

// --- Display / swapchain textures -------------------------------------------

// Display_CreateTexture / Display_DestroyTexture live in `textures.rs`.


// --- Dynamic resolution -----------------------------------------------------

#[no_mangle]
pub extern "C" fn DynamicResolution_IsAutomaticDynamicResolutionScalingSupported() -> bool {
    false
}
#[no_mangle]
pub extern "C" fn DynamicResolution_SetUsingSuggestedResolutionScale(_use_suggested: bool) {}
#[no_mangle]
pub extern "C" fn DynamicResolution_SetMinMaxScalerResolution(_min: f32, _max: f32) {}

// --- Foveation --------------------------------------------------------------

#[no_mangle]
pub extern "C" fn FBGetFoveationLevel() -> f32 {
    0.0
}
#[no_mangle]
pub extern "C" fn FBSetFoveationLevel(_level: f32) {}
#[no_mangle]
pub extern "C" fn FBGetFoveationDynamic() -> bool {
    false
}
#[no_mangle]
pub extern "C" fn UnityFoveation_GetUseFoveatedRenderingLegacyMode() -> bool {
    false
}
#[no_mangle]
pub extern "C" fn UnityFoveation_SetUseFoveatedRenderingLegacyMode(_v: bool) {}
#[no_mangle]
pub extern "C" fn UnityFoveation_intercept_xrGetInstanceProcAddr(p: *const c_void) -> *const c_void {
    p
}

// --- Meta-specific extensions (no-ops off Meta hardware) --------------------

#[no_mangle]
pub extern "C" fn MetaSetAppSpacePosition(_x: f32, _y: f32, _z: f32) {}
#[no_mangle]
pub extern "C" fn MetaSetAppSpaceRotation(_x: f32, _y: f32, _z: f32, _w: f32) {}
#[no_mangle]
pub extern "C" fn MetaSetSpaceWarp(_enabled: bool) {}
#[no_mangle]
pub extern "C" fn MetaSetSubsampledLayout(_enabled: bool) {}

macro_rules! stub_i32_bool {
    ($($name:ident),* $(,)?) => {
        $(#[no_mangle] pub extern "C" fn $name(_a: usize, _b: usize, _c: usize, _d: usize) -> bool { false })*
    };
}

stub_i32_bool!(
    MetaTemporalPixelSynthesis_Create,
    MetaTemporalPixelSynthesis_SetEnabled,
    MetaTemporalPixelSynthesis_SetParams,
);

#[no_mangle]
pub extern "C" fn MetaTemporalPixelSynthesis_Destroy() {}
#[no_mangle]
pub extern "C" fn MetaTemporalPixelSynthesis_OnSessionCreate() {}
#[no_mangle]
pub extern "C" fn MetaTemporalPixelSynthesis_OnSessionDestroy() {}
#[no_mangle]
pub extern "C" fn MetaTemporalPixelSynthesis_HookGetInstanceProcAddr(
    p: *const c_void,
) -> *const c_void {
    p
}

// --- Hand mesh --------------------------------------------------------------

#[no_mangle]
pub extern "C" fn UnityOpenXRHands_GetHandMeshXrResult() -> i32 {
    -1
}
#[no_mangle]
pub extern "C" fn UnityOpenXRHands_TryGetHandMeshDataCounts(
    _hand: c_int,
    _out_vertex_count: *mut u32,
    _out_index_count: *mut u32,
) -> bool {
    false
}
#[no_mangle]
pub extern "C" fn UnityOpenXRHands_TryGetHandMeshData(
    _hand: c_int,
    _vertices: *mut c_void,
    _indices: *mut c_void,
) -> bool {
    false
}

// --- Input provider ---------------------------------------------------------
// Implemented in `ffi.rs` on top of the session state machine.

// --- Spatial / composition-layer extensions (Android XR & EXT) --------------
// All of these are optional feature paths; returning a failure keeps Unity's
// feature flags consistent instead of pretending support exists.

/// Generates no-op `unsafe extern "C"` entry points.
///
/// # Safety
/// Every generated function is an FFI boundary; arguments follow Unity's
/// native contract and are ignored.
macro_rules! stub_ext_void {
    ($($name:ident),* $(,)?) => {
        $(#[no_mangle] pub extern "C" fn $name() {} )*
    };
}

stub_ext_void!(
    EXT_spatial_entity_xrDestroySpatialContextEXT,
    EXT_spatial_entity_xrDestroySpatialEntityEXT,
    EXT_spatial_entity_xrDestroySpatialSnapshotEXT,
    EXT_spatial_persistence_xrDestroySpatialPersistenceContextEXT,
    EXT_spatial_image_tracking_xrDestroySpatialImageTrackingDatabaseEXT,
);

/// Everything that returns a status code answers `XR_ERROR_FUNCTION_UNSUPPORTED`.
const XR_ERROR_FUNCTION_UNSUPPORTED: i32 = -7;

/// Generates `unsafe extern "C"` entry points returning
/// `XR_ERROR_FUNCTION_UNSUPPORTED`.
///
/// # Safety
/// Every generated function is an FFI boundary; arguments follow Unity's
/// native contract and are ignored.
macro_rules! stub_status {
    ($($name:ident),* $(,)?) => {
        $(#[no_mangle] pub extern "C" fn $name(_a: usize, _b: usize, _c: usize, _d: usize) -> i32 { XR_ERROR_FUNCTION_UNSUPPORTED })*
    };
}

stub_status!(
    EXT_spatial_entity_xrCreateSpatialContextAsyncEXT,
    EXT_spatial_entity_xrCreateSpatialContextAsyncEXT_usingContext,
    EXT_spatial_entity_xrCreateSpatialContextCompleteEXT,
    EXT_spatial_entity_xrCreateSpatialContextCompleteEXT_usingContext,
    EXT_spatial_entity_xrCreateSpatialDiscoverySnapshotAsyncEXT,
    EXT_spatial_entity_xrCreateSpatialDiscoverySnapshotCompleteEXT,
    EXT_spatial_entity_xrCreateSpatialDiscoverySnapshotCompleteEXT_usingContext,
    EXT_spatial_entity_xrCreateSpatialEntityFromIdEXT,
    EXT_spatial_entity_xrCreateSpatialUpdateSnapshotEXT,
    EXT_spatial_entity_xrCreateSpatialUpdateSnapshotEXT_usingContext,
    EXT_spatial_entity_xrEnumerateSpatialCapabilitiesEXT,
    EXT_spatial_entity_xrEnumerateSpatialCapabilitiesEXT_usingContext,
    EXT_spatial_entity_xrEnumerateSpatialCapabilityComponentTypesEXT,
    EXT_spatial_entity_xrEnumerateSpatialCapabilityComponentTypesEXT_usingContext,
    EXT_spatial_entity_xrEnumerateSpatialCapabilityFeaturesEXT,
    EXT_spatial_entity_xrEnumerateSpatialCapabilityFeaturesEXT_usingContext,
    EXT_spatial_entity_xrGetSpatialBufferFloatEXT,
    EXT_spatial_entity_xrGetSpatialBufferStringEXT,
    EXT_spatial_entity_xrGetSpatialBufferUint16EXT,
    EXT_spatial_entity_xrGetSpatialBufferUint32EXT,
    EXT_spatial_entity_xrGetSpatialBufferUint8EXT,
    EXT_spatial_entity_xrGetSpatialBufferVector2fEXT,
    EXT_spatial_entity_xrGetSpatialBufferVector3fEXT,
    EXT_spatial_entity_xrQuerySpatialComponentDataEXT,
    EXT_spatial_anchor_xrCreateSpatialAnchorEXT,
    EXT_spatial_anchor_xrCreateSpatialAnchorEXT_usingContext_withNext,
    EXT_spatial_entity_bound_anchor_xrEnumerateSpatialAnchorAttachableComponentsANDROID,
    EXT_spatial_entity_bound_anchor_xrEnumerateSpatialAnchorAttachableComponentsANDROID_UsingContext,
    EXT_spatial_persistence_xrCreateSpatialPersistenceContextAsyncEXT,
    EXT_spatial_persistence_xrCreateSpatialPersistenceContextAsyncEXT_usingContext,
    EXT_spatial_persistence_xrCreateSpatialPersistenceContextCompleteEXT,
    EXT_spatial_persistence_xrCreateSpatialPersistenceContextCompleteEXT_usingContext,
    EXT_spatial_persistence_xrEnumerateSpatialPersistenceScopesEXT,
    EXT_spatial_persistence_xrEnumerateSpatialPersistenceScopesEXT_usingContext,
    EXT_spatial_persistence_operations_xrPersistSpatialEntityAsyncEXT,
    EXT_spatial_persistence_operations_xrPersistSpatialEntityCompleteEXT,
    EXT_spatial_persistence_operations_xrUnpersistSpatialEntityAsyncEXT,
    EXT_spatial_persistence_operations_xrUnpersistSpatialEntityCompleteEXT,
    EXT_spatial_image_tracking_xrCreateSpatialImageTrackingDatabaseAsyncEXT,
    EXT_spatial_image_tracking_xrCreateSpatialImageTrackingDatabaseAsyncEXT_usingContext,
    EXT_spatial_image_tracking_xrCreateSpatialImageTrackingDatabaseCompleteEXT,
    EXT_spatial_image_tracking_xrCreateSpatialImageTrackingDatabaseCompleteEXT_usingContext,
    EXT_spatial_image_tracking_xrEnumerateSpatialReferenceImageFormatsEXT,
    EXT_spatial_image_tracking_xrEnumerateSpatialReferenceImageFormatsEXT_usingContext,
    ANDROID_spatial_discovery_raycast_xrCreateSpatialRaycastSnapshotANDROID,
    ANDROID_spatial_discovery_raycast_xrCreateSpatialRaycastSnapshotANDROID_usingContext,
    EXT_future_xrPollFutureEXT,
    EXT_future_xrPollFutureEXT_usingContext,
    EXT_future_xrCancelFutureEXT,
    EXT_future_xrCancelFutureEXT_usingContext,
);

#[no_mangle]
pub extern "C" fn xr_performance_settings_setEventCallback(_cb: *const c_void) -> bool {
    false
}
#[no_mangle]
pub extern "C" fn xr_performance_settings_setPerformanceLevel(_d: c_int, _s: c_int, _l: c_int) -> bool {
    false
}

// --- Stats ------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn runtime_RegisterStatsDescriptor(
    _name: *const c_char,
    _flags: u32,
) -> u64 {
    0
}
#[no_mangle]
pub extern "C" fn runtime_SetStatAsFloat(_id: u64, _value: f32) {}

// --- Composition layers -----------------------------------------------
// Implemented in `composition.rs` (real swapchain/layer bookkeeping).

// --- Data access helpers used by hands/Android XR ---------------------------

#[no_mangle]
pub extern "C" fn GetDataForRead(_a: usize, _b: usize) -> *const c_void {
    std::ptr::null()
}
#[no_mangle]
pub extern "C" fn GetLUTData(_a: usize) -> *const c_void {
    std::ptr::null()
}
#[no_mangle]
pub extern "C" fn EndDataAccess(_a: usize) {}
