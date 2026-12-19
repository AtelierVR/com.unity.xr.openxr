//! Unity XR SDK interop: the display provider Unity needs.
//!
//! ## Why this exists
//!
//! XR Plug-in Management does not only call `UnityPluginLoad` with the Vulkan
//! interface. Before it can bring up an XR loader it asks the plugin to
//! register a **display provider** through `IUnityXRDisplayInterface`
//! (obtained from `IUnityInterfaces`, like `IUnityGraphicsVulkan`). Without one
//! the subsystem logs:
//!
//! ```text
//! [Subsystems] Loading plugin UnityOpenXR for subsystem OpenXR Display...
//! [Subsystems] Failed to initialize subsystem OpenXR Display [error: 1]
//! XR Initialization failed, will try to restart xr periodically.
//! ```
//!
//! …then XR Management falls through to the next loader (OpenVR here), which is
//! exactly the symptom that was observed.
//!
//! ## GUID provenance
//!
//! `IUnityXRDisplayInterface`'s GUID is not in the headers Unity ships (only
//! `IUnityGraphicsVulkan.h` is). It is, however, compiled into every XR SDK
//! plugin. It was extracted from `libXRSDKOpenVR.so`
//! (`GetUnityInterfaceGUID<IUnityXRDisplayInterface>`), and the extraction
//! method was validated against `IUnityGraphicsVulkan`: the same procedure
//! recovers `0x95355348d4ef4e11` / `0x9789313dfcffcc87`, which is the Vulkan
//! v1 GUID this crate already uses successfully.

use std::ffi::c_void;

use crate::unity_vulkan::{fetch_interface, UnityInterfaceGuid};

/// `IUnityXRDisplayInterface`, as used by `libXRSDKOpenVR.so`.
pub const GUID_XR_DISPLAY: UnityInterfaceGuid = UnityInterfaceGuid {
    high: 0x940e_64d2_e522_43ec,
    low: 0xa348_f302_6b1b_1193,
};

/// `IUnityXRInputInterface`, from `GetUnityInterfaceGUID<IUnityXRInputInterface>()`
/// in `libXRSDKOpenVR.so` (0x3b79e).
pub const GUID_XR_INPUT: UnityInterfaceGuid = UnityInterfaceGuid {
    high: 0x2b53_fa87_1cda_6802,
    low: 0x942b_ca0c_8ef1_3193,
};

/// Probe the display interface without touching its vtable.
///
/// Deliberately side-effect free: it only reports whether Unity hands us the
/// interface for [`GUID_XR_DISPLAY`]. That single fact decides whether the
/// extracted GUID is the right one, which is the first thing to establish
/// before implementing a provider.
///
/// # Safety
/// `unity_interfaces` must be the pointer Unity passes to `UnityPluginLoad`.
pub unsafe fn probe_display_interface(unity_interfaces: *mut c_void) -> Option<*mut c_void> {
    if unity_interfaces.is_null() {
        return None;
    }
    let iface = unsafe { fetch_interface(unity_interfaces, &GUID_XR_DISPLAY) };
    if iface.is_null() {
        None
    } else {
        Some(iface)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_halves_are_not_swapped() {
        // Validated against IUnityGraphicsVulkan in `unity_vulkan`; the same
        // layout applies here, so the halves must not be swapped.
        assert_eq!(GUID_XR_DISPLAY.high, 0x940e_64d2_e522_43ec);
        assert_eq!(GUID_XR_DISPLAY.low, 0xa348_f302_6b1b_1193);
    }

    #[test]
    fn null_interfaces_yields_none() {
        assert!(unsafe { probe_display_interface(std::ptr::null_mut()) }.is_none());
    }
}
