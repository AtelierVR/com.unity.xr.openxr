//! `session_*` — the real OpenXR lifecycle.
//!
//! Stage 1 creates the instance and system and reports the correct state
//! machine to Unity. Session creation needs the graphics binding (Vulkan +
//! `xrGetVulkanGraphicsDeviceKHR`), which is stage 2: until then
//! `session_CreateSessionIfNeeded` reports `false` plus a readable
//! `session_GetLastError`, which Unity surfaces in Project Validation.

use std::ffi::{c_char, c_void, CString};
use std::os::raw::c_int;

use openxr as xr;

use crate::state::{notify, state, NativeEvent};

fn api_version() -> xr::Version {
    let (ma, mi, pa) = state().api_version;
    xr::Version::new(ma as u16, mi as u16, pa)
}

/// Build the extension set handed to `xrCreateInstance`.
///
/// `XR_KHR_vulkan_enable2` is mandatory: without a graphics binding no session
/// can ever be created on Linux. Unknown/unsupported names are simply ignored
/// by the runtime, so we pass the requested list through untouched.
fn extension_set() -> xr::ExtensionSet {
    let mut set = xr::ExtensionSet::default();
    set.khr_vulkan_enable2 = true;
    for name in state().requested_extensions.iter() {
        match name.as_str() {
            "XR_KHR_vulkan_enable" => set.khr_vulkan_enable = true,
            "XR_KHR_composition_layer_depth" => set.khr_composition_layer_depth = true,
            "XR_KHR_visibility_mask" => set.khr_visibility_mask = true,
            "XR_EXT_hp_mixed_reality_controller" => set.ext_hp_mixed_reality_controller = true,
            "XR_KHR_convert_timespec_time" => set.khr_convert_timespec_time = true,
            _ => {}
        }
    }
    set
}

#[no_mangle]
pub extern "C" fn session_RequestOpenXRApiVersion(major: u32, minor: u32, patch: u32) {
    state().api_version = (major, minor, patch);
}

/// Create the `XrInstance`. Returns false and sets last_error on failure.
#[no_mangle]
pub extern "C" fn session_InitializeSession() -> bool {
    {
        let s = state();
        if s.instance.is_some() {
            return true;
        }
    }

    let app_name = state().app_name.clone();
    let engine_version = state().engine_version.clone();
    let version = api_version();

    let app_info = xr::ApplicationInfo {
        application_name: &app_name,
        application_version: 0,
        engine_name: &engine_version,
        engine_version: 0,
        api_version: version,
    };

    let extensions = extension_set();

    let entry = match unsafe { xr::Entry::load(&()) } {
        Ok(e) => e,
        Err(e) => {
            crate::state::set_error(format!(
                "OpenXR loader not found (is an OpenXR runtime installed?): {e}"
            ));
            return false;
        }
    };

    let instance = match entry.create_instance(&app_info, &extensions, &[], &()) {
        Ok(i) => i,
        Err(e) => {
            crate::state::set_error(format!("xrCreateInstance failed: {e}"));
            return false;
        }
    };

    let props = match instance.properties() {
        Ok(p) => p,
        Err(e) => {
            crate::state::set_error(format!("xrGetInstanceProperties failed: {e}"));
            return false;
        }
    };

    {
        let mut s = state();
        s.runtime_name = props.runtime_name;
        s.runtime_version = props.runtime_version.into_raw();
        // Extension enumeration lives on the entry point, not the instance.
        // `names()` yields NUL-terminated `&[u8]` as handed to us by the loader.
        s.available_extensions = entry
            .enumerate_extensions()
            .map(|list| {
                list.names()
                    .into_iter()
                    .map(|n| String::from_utf8_lossy(n).trim_end_matches('\0').to_owned())
                    .collect()
            })
            .unwrap_or_default();
        let interesting: Vec<String> = s
            .available_extensions
            .iter()
            .filter(|e| e.contains("hand") || e.contains("palm") || e.contains("eye"))
            .cloned()
            .collect();
        log::info!("[openxr-shim] runtime extensions: {interesting:?}");
        s.instance = Some(instance);
    }

    notify(NativeEvent::XrInstanceChanged, 0);
    notify(NativeEvent::XrSetupConfigValues, 0);
    true
}

/// Query the HMD system. Mirrors `xrGetSystem`.
#[no_mangle]
pub extern "C" fn session_SystemReady() -> bool {
    match state().system_id {
        Some(_) => true,
        None => false,
    }
}

/// Stage 1: pick the system so `NativeConfig_*` getters are meaningful.
/// Called by the loader before `CreateSessionIfNeeded`.
#[no_mangle]
pub extern "C" fn session_GetSystem() -> bool {
    let instance = match &state().instance {
        Some(i) => i.clone(),
        None => return false,
    };

    let ff = xr::FormFactor::from_raw(state().form_factor);

    match instance.system(ff) {
        Ok(sys) => {
            let raw = sys.into_raw();
            state().system_id = Some(sys);
            notify(NativeEvent::XrSystemIdChanged, raw);
            true
        }
        Err(e) => {
            crate::state::set_error(format!("xrGetSystem failed: {e}"));
            false
        }
    }
}

/// Needs the graphics binding; stage 2. Reports a clear, actionable error.
#[no_mangle]
pub extern "C" fn session_CreateSessionIfNeeded() -> bool {
    if state().session.is_some() {
        return true;
    }

    if state().instance.is_none() && !session_InitializeSession() {
        return false;
    }
    if state().system_id.is_none() && !session_GetSystem() {
        return false;
    }

    crate::state::set_error(
        "Linux x64 session creation requires a Vulkan graphics binding \
         (XR_KHR_vulkan_enable2 + xrGetVulkanGraphicsDeviceKHR). \
         This shim currently implements the instance/system stage only.",
    );
    false
}

#[no_mangle]
pub extern "C" fn session_BeginSession() {
    notify(NativeEvent::XrBeginSession, 0);
    notify(NativeEvent::XrSessionStateChanged, 0);
}

#[no_mangle]
pub extern "C" fn session_EndSession() {
    notify(NativeEvent::XrEndSession, 0);
}

#[no_mangle]
pub extern "C" fn session_DestroySession() {
    notify(NativeEvent::XrDestroySession, 0);
    let mut s = state();
    if let Some(session) = s.session.take() {
        drop(session);
    }
}

#[no_mangle]
pub extern "C" fn session_SetSuccessfullyInitialized(_value: bool) {}

#[no_mangle]
pub extern "C" fn session_GetSoftRestartLoopAtInitialization() -> bool {
    false
}

#[no_mangle]
pub extern "C" fn session_SetSoftRestartLoopAtInitialization(_v: bool) {}

#[no_mangle]
pub extern "C" fn session_RequestExitSession() {
    notify(NativeEvent::XrRequestRestartLoop, 0);
}

#[no_mangle]
pub extern "C" fn session_GetSessionState(old_state: *mut c_int, new_state: *mut c_int) {
    let (a, b) = state().session_state;
    unsafe {
        if !old_state.is_null() {
            *old_state = a;
        }
        if !new_state.is_null() {
            *new_state = b;
        }
    }
}

#[no_mangle]
pub extern "C" fn session_GetLastError(out_error: *mut *const c_char) -> bool {
    // Return a stable pointer that lives as long as the state entry.
    thread_local! {
        static LAST: std::cell::RefCell<CString> = std::cell::RefCell::new(CString::default());
    }
    let msg = state()
        .last_error
        .clone()
        .unwrap_or_else(|| CString::new("").unwrap());
    LAST.with(|slot| {
        *slot.borrow_mut() = msg;
        unsafe {
            if !out_error.is_null() {
                *out_error = slot.borrow().as_ptr();
            }
        }
    });
    true
}

/// Feeds `xrPollEvent` results back to C#. `PollEventRouter` relies on this for
/// `dimmingLevelChanged` and any other feature event.
#[no_mangle]
pub extern "C" fn messagepump_RegisterPollEventCallback(cb: *const c_void) {
    let cb: Option<super::state::PollEventCallback> = if cb.is_null() {
        None
    } else {
        // SAFETY: Unity passes a function pointer matching our signature.
        Some(unsafe { std::mem::transmute(cb) })
    };
    state().poll_event_cb = cb;
}

#[no_mangle]
pub extern "C" fn messagepump_UnregisterPollEventCallback() {
    state().poll_event_cb = None;
}

#[no_mangle]
pub extern "C" fn messagepump_PumpMessageLoop() {
    // No session yet in stage 1, so no events to pump.
}

/// Entry points used by Unity before the session exists.
#[no_mangle]
pub extern "C" fn main_LoadOpenXRLibrary() -> bool {
    true
}

#[no_mangle]
pub extern "C" fn main_UnloadOpenXRLibrary() {}
