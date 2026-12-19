//! `unity_ext_*` — extension bookkeeping and path helpers.
//!
//! Unity asks these before creating the instance to fill the OpenXR settings UI
//! and to decide which features can be enabled.

use std::ffi::{c_char, CString};
use std::os::raw::c_int;

use crate::state::{cstr, state};

thread_local! {
    static SCRATCH: std::cell::RefCell<CString> = std::cell::RefCell::new(CString::default());
}

fn lend(s: &str) -> *const c_char {
    SCRATCH.with(|slot| {
        *slot.borrow_mut() = CString::new(s.replace('\0', "")).unwrap_or_default();
        slot.borrow().as_ptr()
    })
}

#[no_mangle]
pub extern "C" fn unity_ext_GetExtensionVersion(_name: *const c_char) -> u32 {
    1
}

#[no_mangle]
/// # Safety
/// FFI entry point: pointer arguments must be null or valid for the
/// lifetime of the call, as documented by Unity's native contract.
pub unsafe extern "C" fn unity_ext_RequestEnableExtensionString(ext: *const c_char) -> bool {
    match cstr(ext) {
        Some(name) if !name.is_empty() => {
            let mut s = state();
            if !s.requested_extensions.iter().any(|e| e == name) {
                s.requested_extensions.push(name.to_owned());
            }
            true
        }
        _ => false,
    }
}

#[no_mangle]
/// # Safety
/// `ext` must be null or a valid NUL-terminated C string.
pub unsafe extern "C" fn unity_ext_IsExtensionRequested(ext: *const c_char) -> bool {
    let Some(name) = cstr(ext) else {
        return false;
    };
    state().requested_extensions.iter().any(|e| e == name)
}

#[no_mangle]
/// # Safety
/// `ext` must be null or a valid NUL-terminated C string.
pub unsafe extern "C" fn unity_ext_IsExtensionEnabled(ext: *const c_char) -> bool {
    let Some(name) = cstr(ext) else {
        return false;
    };
    state().available_extensions.iter().any(|e| e == name)
}

#[no_mangle]
/// # Safety
/// `ext` must be null or a valid NUL-terminated C string.
pub unsafe extern "C" fn unity_ext_IsSystemExtensionEnabled(ext: *const c_char) -> bool {
    unity_ext_IsExtensionEnabled(ext)
}

#[no_mangle]
pub extern "C" fn unity_ext_GetEnabledExtensionCount() -> u32 {
    state().requested_extensions.len() as u32
}

/// # Safety
/// `out_name` must be null or point to a writable pointer.
#[no_mangle]
pub unsafe extern "C" fn unity_ext_GetEnabledExtensionName(
    index: u32,
    out_name: *mut *const c_char,
) -> bool {
    let name = state().requested_extensions.get(index as usize).cloned();
    let Some(name) = name else {
        return false;
    };
    let ptr = lend(&name);
    unsafe {
        if !out_name.is_null() {
            *out_name = ptr;
        }
    }
    true
}

// --- OpenXR path <-> string -------------------------------------------------

#[no_mangle]
/// # Safety
/// FFI entry point: pointer arguments must be null or valid for the
/// lifetime of the call, as documented by Unity's native contract.
pub unsafe extern "C" fn Internal_StringToPath(_path: *const c_char, out_atom: *mut u64) -> bool {
    // Path atoms require an XrInstance; until one exists Unity only calls this
    // for the interaction profile list, which it can resolve later.
    unsafe {
        if !out_atom.is_null() {
            *out_atom = 0;
        }
    }
    false
}

#[no_mangle]
/// # Safety
/// FFI entry point: pointer arguments must be null or valid for the
/// lifetime of the call, as documented by Unity's native contract.
pub unsafe extern "C" fn Internal_PathToString(atom: u64, out_len: *mut c_int) -> *const c_char {
    let text = format!("/user/hand/{atom}");
    let ptr = lend(&text);
    unsafe {
        if !out_len.is_null() {
            *out_len = text.len() as c_int;
        }
    }
    ptr
}

#[no_mangle]
pub extern "C" fn Internal_GetCurrentInteractionProfile(_hand: c_int) -> u64 {
    0
}
