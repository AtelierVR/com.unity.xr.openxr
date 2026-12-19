//! Linux x64 drop-in replacement for Unity's `libUnityOpenXR.so`.
//!
//! ## Why
//! Unity's OpenXR Plugin only ships `libUnityOpenXR` for Android (arm64) and
//! Windows/macOS. This crate re-implements the **same C ABI** so Unity's C#
//! layer (`DllImport("UnityOpenXR")`) resolves on Linux x64.
//!
//! ## Scope (stage 1, implemented)
//! - Loader bootstrap: `NativeConfig_SetCallbacks`, `SetApplicationInfo`,
//!   `SetProcAddressPtrAndLoadStage1`.
//! - Real OpenXR: `session_InitializeSession` (xrCreateInstance),
//!   `session_GetSystem` (xrGetSystem), runtime/extension introspection,
//!   `unity_ext_*` bookkeeping.
//! - Full symbol coverage: all 147 entry points Unity binds are exported, so
//!   no `EntryPointNotFoundException` is possible.
//!
//! ## Scope (stage 2, stubbed with explicit failures)
//! - `session_CreateSessionIfNeeded`: needs the Vulkan graphics binding.
//! - Composition layers, foveation, hand mesh, spatial/Android XR, input
//!   provider, temporal pixel synthesis.
//!
//! Stubs fail deterministically (`XR_ERROR_FUNCTION_UNSUPPORTED`) rather than
//! lying about support, so Unity's feature flags stay truthful.

// The crate name is dictated by Unity's DllImport("UnityOpenXR").
#![allow(non_snake_case)]

// The library target is `UnityOpenXR` (Unity's P/Invoke name) while the
// package is `unity_openxr_shim`. Integration tests must import the *crate
// name*, i.e. `UnityOpenXR::...`.

pub mod extensions;
pub mod native_config;
pub mod state;
pub mod stubs;

// Runtime abstraction + Unity-facing state machine.
pub mod runtime;
pub mod shim;

// Composition layers: pure state (`layers`) + its C ABI (`composition`).
pub mod composition;
pub mod input_state;
pub mod layers;
pub mod xr_input;

// Live runtime adapter and the C ABI wiring on top of the shim.
pub mod ffi;
pub mod live;

// Graphics backend dispatch (renderer detection + per-API selection).
pub mod gfx;

// Unity's Vulkan device hand-off (IUnityGraphicsVulkanV2).
pub mod crashlog;
pub mod render_source;
pub mod texture_handoff;
pub mod textures;
pub mod unity_vulkan;
pub mod vk_blit;
pub mod vk_engine;

// Unity XR SDK display provider interop.
pub mod xr_display;
pub mod xr_sdk;

// Locating the OpenXR loader on Linux (Unity ships it out-of-namespace).
pub mod loader;

// Deterministic mocks; used by the test suite and by `--features mock`.
pub mod mock;

// Entry points Unity P/Invokes beyond the original 147 (see module docs).
pub mod hands;
pub mod mock_api;
pub mod native_config_ext;
