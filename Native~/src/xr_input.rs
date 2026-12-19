//! Unity XR input provider.
//!
//! Unity only creates entries in `UnityEngine.XR.InputDevices` for devices a
//! native provider reports, and it only refreshes `XRNodeState` from the
//! provider's `updateDeviceState` callback. With no provider Unity sees an
//! empty device list, which is exactly what this module fixes.
//!
//! ## The ABI
//!
//! `IUnityXRInputInterface` is a plain array of function pointers. The offsets
//! below were recovered from the reference implementation Unity ships for
//! Android (`Runtime/android/arm64/libUnityOpenXR.so`, which is *not* stripped
//! and still carries its DWARF), then cross-checked against its disassembly:
//!
//! ```text
//! 0x00 RegisterLifecycleProvider(name, id, lifecycle)   [verified at runtime]
//! 0x08 RegisterProvider(const UnityXRInputProvider*)    [wrapper slot 1]
//! 0x10 SendInputDeviceConnected(deviceId, userPath, name, serial)
//! 0x18 SendInputDeviceDisconnected(deviceId)
//! 0x40 DeviceDefinition_SetName(def, name)
//! 0x48 DeviceDefinition_SetCharacteristics(def, flags)
//! 0x50 DeviceDefinition_SetManufacturer(def, name)
//! 0x58 DeviceDefinition_SetSerialNumber(def, serial)
//! 0x78 DeviceDefinition_AddFeatureWithUsage(def, name, type, usage)
//! 0x90 DeviceState_SetBinaryValue(state, index, bool)
//! 0x98 DeviceState_SetDiscreteStateValue(state, index, uint32)
//! 0xb0 DeviceState_SetAxis3DValue(state, index, x, y, z)
//! 0xb8 DeviceState_SetRotationValue(state, index, x, y, z, w)
//! ```
//!
//! The provider struct Unity fills with our callbacks (offsets recovered from
//! `Input_Initialize` in the same library):
//!
//! ```text
//! +0x00 userData
//! +0x08 update(updateType)
//! +0x10 fillDeviceDefinition(deviceId, definition)
//! +0x20 updateDeviceState(deviceId, updateType, state)
//! +0x28 handleEvent(deviceId, eventType, eventData, size)
//! +0x38 sendHapticImpulse(deviceId, channel, amplitude, duration)
//! +0x48 queryHapticCapabilities / +0x50 stopHaptics
//! +0x58 queryTrackingOriginMode / +0x60 supportedTrackingOriginModes
//! +0x68 setTrackingOriginMode / +0x70 updateDeviceStateAtTime
//! ```
//!
//! Device ids are *ours*: we pick them, hand them to Unity through
//! `SendInputDeviceConnected`, and Unity then asks us to describe (once) and
//! update (every frame) each of them.

use std::ffi::c_void;
use std::sync::Mutex;

use crate::input_state;

// --- interface layout -------------------------------------------------------

/// `RegisterProvider(const UnityXRInputProvider*)`. Confirmed empirically: slot 0x08 is
/// NULL on this build while 0x48 holds a real implementation.

/// `UnityXRInputFeatureType` values, confirmed against the reference build
/// (`0x01` binary, `0x02` discrete states, `0x05` axis3D, `0x06` rotation).
const FEATURE_BINARY: u32 = 1;
const FEATURE_DISCRETE_STATES: u32 = 2;
const FEATURE_AXIS1D: u32 = 3;
const FEATURE_AXIS2D: u32 = 4;
const FEATURE_AXIS3D: u32 = 5;
const FEATURE_ROTATION: u32 = 6;

/// `InputDeviceCharacteristics` bits, exactly as Unity exposes them to C#.
///
/// These are NOT the old native header values: `HeldInHand` is 0x4 (not 0x2),
/// `TrackedDevice` 0x20 (not 0x10), `Controller` 0x40 (not 0x20). Using the
/// stale values makes a controller report itself as `Camera | EyeTracking` with
/// no `Controller` flag, which is why Nox.XR would not treat it as a hand.
const CHAR_HEAD_MOUNTED: u32 = 1 << 0;
const CHAR_HELD_IN_HAND: u32 = 1 << 2;
const CHAR_TRACKED_DEVICE: u32 = 1 << 5;
const CHAR_CONTROLLER: u32 = 1 << 6;
const CHAR_LEFT: u32 = 1 << 8;
const CHAR_RIGHT: u32 = 1 << 9;

// --- device ids -------------------------------------------------------------

pub const DEVICE_HMD: u32 = 1;
pub const DEVICE_LEFT: u32 = 2;
pub const DEVICE_RIGHT: u32 = 3;

// Feature indices are the order `fill_device_definition` adds them; the same
// indices are reused by `update_device_state`.

/// Which device a callback refers to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Head,
    Hand,
}

fn kind_of(device_id: u32) -> Option<Kind> {
    match device_id {
        DEVICE_HMD => Some(Kind::Head),
        DEVICE_LEFT | DEVICE_RIGHT => Some(Kind::Hand),
        _ => None,
    }
}

fn is_left(device_id: u32) -> bool {
    device_id == DEVICE_LEFT
}

// --- provider struct --------------------------------------------------------

type TickFn = unsafe extern "C" fn(*mut c_void, *mut c_void, i32);
type FillDefinitionFn =
    unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void);
type UpdateStateFn =
    unsafe extern "C" fn(*mut c_void, *mut c_void, u32, i32, *mut c_void);
type HandleEventFn =
    unsafe extern "C" fn(*mut c_void, *mut c_void, u32, u32, *mut c_void, u32);

/// Callback table handed to Unity. Offsets are load-bearing; see the module
/// docs. Unused slots stay null, which Unity treats as "not supported".
#[repr(C)]
struct UnityXRInputProvider {
    user_data: *mut c_void,               // +0x00
    update: TickFn,                       // +0x08
    fill_device_definition: FillDefinitionFn, // +0x10
    reserved_18: *mut c_void,             // +0x18
    update_device_state: UpdateStateFn,   // +0x20
    handle_event: HandleEventFn,          // +0x28
    reserved_30: *mut c_void,             // +0x30
    send_haptic_impulse: *mut c_void,     // +0x38
    reserved_40: *mut c_void,             // +0x40
    query_haptic_capabilities: *mut c_void, // +0x48
    stop_haptics: *mut c_void,            // +0x50
    query_tracking_origin_mode: *mut c_void, // +0x58
    supported_tracking_origin_modes: *mut c_void, // +0x60
    set_tracking_origin_mode: *mut c_void, // +0x68
    update_device_state_at_time: *mut c_void, // +0x70
}

// SAFETY: the table is immutable after initialisation and only holds function
// pointers plus a user-data word; Unity reads it from any thread.
unsafe impl Send for UnityXRInputProvider {}
// SAFETY: see above — no interior mutability, no aliasing mutable state.
unsafe impl Sync for UnityXRInputProvider {}

/// Called by Unity once per input update, before it asks for device states.
/// Leaving it null keeps Unity from ever pulling state, so it is the pump that
/// makes `FillDeviceDefinition`/`UpdateDeviceState` happen at all.
unsafe extern "C" fn tick(_user: *mut c_void, _provider: *mut c_void, update_type: i32) {
    static TICKS: Mutex<u32> = Mutex::new(0);
    let mut n = TICKS.lock().unwrap_or_else(|e| e.into_inner());
    *n += 1;
    if *n <= 3 || n.is_multiple_of(600) {
        log::info!("[openxr-shim] XRInput: Tick(updateType {update_type}) #{}", *n);
    }
}

/// `HandleEvent`. `RegisterInputProvider` rejects the whole table when this is
/// null, so it must exist even though nothing sends us events.
unsafe extern "C" fn handle_event(
    _handle: *mut c_void,
    _user: *mut c_void,
    event_type: u32,
    device_id: u32,
    _data: *mut c_void,
    _size: u32,
) {
    log::debug!("[openxr-shim] XRInput: HandleEvent(type {event_type}, device {device_id})");
}

static PROVIDER: UnityXRInputProvider = UnityXRInputProvider {
    user_data: std::ptr::null_mut(),
    update: tick,
    fill_device_definition: fill_device_definition,
    reserved_18: std::ptr::null_mut(),
    update_device_state: update_device_state,
    handle_event: handle_event,
    reserved_30: std::ptr::null_mut(),
    send_haptic_impulse: std::ptr::null_mut(),
    reserved_40: std::ptr::null_mut(),
    query_haptic_capabilities: std::ptr::null_mut(),
    stop_haptics: std::ptr::null_mut(),
    query_tracking_origin_mode: std::ptr::null_mut(),
    supported_tracking_origin_modes: std::ptr::null_mut(),
    set_tracking_origin_mode: std::ptr::null_mut(),
    update_device_state_at_time: std::ptr::null_mut(),
};

/// The `IUnityXRInputInterface*` Unity handed us in `Initialize`.
static IFACE: Mutex<Option<usize>> = Mutex::new(None);

/// Unity's `UnityXRInput*` subsystem object, passed to the lifecycle callbacks.
///
/// Every `IUnityXRInputInterface` slot takes it as the first argument, which is
/// why the interface alone is not enough to register anything.
static HANDLE: Mutex<Option<usize>> = Mutex::new(None);

fn handle() -> Option<*mut c_void> {
    let guard = HANDLE.lock().unwrap_or_else(|e| e.into_inner());
    guard.map(|p| p as *mut c_void)
}

/// Whether the Unity-side bridge may be used.
///
/// The OpenXR half (action set, poses, buttons) is always on; the Unity half
/// drives `IUnityXRInputInterface` so UnityEngine.XR sees the HMD and
/// controllers as real `XRNode` devices (`GetDevicesAtXRNode(XRNode.Head)`).
///
/// Enabled by default: without it the editor keeps its `DesktopController`
/// fallback because no `XRNode.Head` device exists. Set
/// `UNITY_OPENXR_SHIM_INPUT=0` (or `false`) to opt out if a future Unity build
/// shifts the interface slots.
pub fn bridge_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        match std::env::var("UNITY_OPENXR_SHIM_INPUT") {
            Ok(v) => !(v == "0" || v.eq_ignore_ascii_case("false")),
            Err(_) => true,
        }
    })
}

/// Probe one level deeper: `iface[0]` pointed into `.data.rel.ro`, which means
/// the interface may be an object whose first word is a *table pointer* rather
/// than a plain array of functions. Read-only, therefore safe.
pub fn log_nested_table(iface: *mut c_void) {
    if iface.is_null() {
        return;
    }
    // SAFETY: `iface[0]` was already read by `log_vtable`; the pointer may be
    // null but never dereferenced unless non-null.
    let table = unsafe { *(iface as *const *const *const c_void) };
    if table.is_null() {
        return;
    }
    for index in 0..48usize {
        // SAFETY: reading a pointer-sized slot from the candidate table.
        let raw = unsafe { *table.add(index) };
        if raw.is_null() {
            continue;
        }
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid out-parameter for `dladdr`.
        if unsafe { libc::dladdr(raw, &mut info) } != 0 {
            let module = if info.dli_fname.is_null() {
                "<unknown>".to_string()
            } else {
                // SAFETY: `dli_fname` is NUL-terminated and owned by the loader.
                unsafe { std::ffi::CStr::from_ptr(info.dli_fname) }
                    .to_string_lossy()
                    .into_owned()
            };
            let offset = (raw as usize).wrapping_sub(info.dli_fbase as usize);
            log::info!(
                "[openxr-shim] XRInput method[{index}] (0x{:02x}) = {raw:p} ({} + {offset:#x})",
                index * 8,
                shorten(&module)
            );
        }
    }
}

/// Log every non-null interface slot with its module and offset.
///
/// Read-only and therefore safe: it is how the remaining offsets get pinned
/// down without guessing at call signatures.
pub fn log_vtable(iface: *mut c_void) {
    if iface.is_null() {
        return;
    }
    for index in 0..32usize {
        // SAFETY: reading the vtable of a live interface; only the slots Unity
        // documented as function pointers are read (first 32).
        let raw = unsafe { *((iface as *const u8).add(index * 8) as *const *mut c_void) };
        if raw.is_null() {
            continue;
        }
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid out-parameter for `dladdr`.
        if unsafe { libc::dladdr(raw, &mut info) } != 0 {
            let module = if info.dli_fname.is_null() {
                "<unknown>".to_string()
            } else {
                // SAFETY: `dli_fname` is a NUL-terminated path owned by the loader.
                unsafe { std::ffi::CStr::from_ptr(info.dli_fname) }
                    .to_string_lossy()
                    .into_owned()
            };
            let offset = (raw as usize).wrapping_sub(info.dli_fbase as usize);
            log::info!(
                "[openxr-shim] XRInput vtable[0x{:02x}] = {raw:p} ({} + {offset:#x})",
                index * 8,
                shorten(&module)
            );
        }
    }
}

fn shorten(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Read one entry of the `IUnityXRInputInterface` function table.
///
/// The interface is a plain `void*[]` of function pointers, so `slot(iface, 1)`
/// is literally `iface[0x08]`. Reading it is safe; calling it is not, hence the
/// `unsafe` at every use site.
fn slot(iface: *mut c_void, index: usize) -> Option<*const c_void> {
    if iface.is_null() {
        return None;
    }
    // SAFETY: `iface` is the live interface table; `index` stays small.
    let raw = unsafe { *((iface as *const u8).add(index * 8) as *const *const c_void) };
    if raw.is_null() {
        None
    } else {
        Some(raw)
    }
}

/// Transmute a slot into a callable of the caller's signature.
unsafe fn fn_at<F: Copy>(iface: *mut c_void, index: usize) -> Option<F> {
    let raw = slot(iface, index)?;
    // SAFETY: caller guarantees `index` names an `F`-shaped function.
    Some(unsafe { std::mem::transmute_copy::<*const c_void, F>(&raw) })
}

/// Log every non-null interface slot with the module that owns it.
pub fn log_slots(iface: *mut c_void, count: usize) {
    for index in 0..count {
        let Some(raw) = slot(iface, index) else {
            continue;
        };
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a valid out-parameter for `dladdr`.
        if unsafe { libc::dladdr(raw, &mut info) } != 0 {
            let module = if info.dli_fname.is_null() {
                "<unknown>".to_string()
            } else {
                // SAFETY: `dli_fname` is a NUL-terminated loader-owned string.
                unsafe { std::ffi::CStr::from_ptr(info.dli_fname) }
                    .to_string_lossy()
                    .into_owned()
            };
            let offset = (raw as usize).wrapping_sub(info.dli_fbase as usize);
            log::info!(
                "[openxr-shim] XRInput slot[0x{:02x}] = {raw:p} ({} + {offset:#x})",
                index * 8,
                shorten(&module)
            );
        }
    }
}

fn interface() -> Option<*mut c_void> {
    let guard = IFACE.lock().unwrap_or_else(|e| e.into_inner());
    guard.map(|p| p as *mut c_void)
}

/// Offsets of `XRInputSubsystem` methods inside `Unity.real` for Unity
/// 6000.4.4f1 on Linux x64, recovered from the binary's own symbols.
///
/// These are used to *locate* a virtual slot (the vtable order is not part of
/// any header) and are matched by `(entry - module_base)`, so a different
/// Unity build simply fails to match instead of calling the wrong method.
const OFF_REGISTER_INPUT_PROVIDER: usize = 0x4e4c390;
const OFF_CONNECT_NEW_DEVICE: usize = 0x4e4c960;
const OFF_DEVICE_CONNECTED: usize = 0x4e4c5a0;
const OFF_DISCONNECT_DEVICE: usize = 0x4e4cc30;
const OFF_DEVICE_DISCONNECTED: usize = 0x4e4c830;

/// `iface` is the C++ `XRInputSubsystem` object: its first word is the vtable.
///
/// # Safety
/// `iface` must be the live interface pointer and the vtable must still be
/// mapped.
unsafe fn vtable(iface: *mut c_void) -> Option<*const *const c_void> {
    if iface.is_null() {
        return None;
    }
    // SAFETY: first word of a polymorphic C++ object.
    let vt = unsafe { *(iface as *const *const *const c_void) };
    if vt.is_null() {
        None
    } else {
        Some(vt)
    }
}

/// Base address of the module that implements the subsystem (i.e. `Unity.real`).
///
/// Taken from the first vtable entry, so no hard-coded load address is needed
/// and ASLR is irrelevant.
///
/// # Safety
/// `iface` must be the live subsystem object.
unsafe fn module_base(iface: *mut c_void) -> Option<usize> {
    // SAFETY: `vtable` validates the pointer.
    let vt = unsafe { vtable(iface) }?;
    // SAFETY: first entry is a real function pointer.
    let first = unsafe { *vt };
    if first.is_null() {
        return None;
    }
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a valid out-parameter for `dladdr`.
    if unsafe { libc::dladdr(first, &mut info) } == 0 {
        return None;
    }
    Some(info.dli_fbase as usize)
}

/// Resolve a *non-virtual* `XRInputSubsystem` method by its symbol offset.
///
/// `RegisterInputProvider` is not in the vtable (it is a plain member
/// function), so the only way to reach it is `module_base + offset`. The
/// offsets below belong to Unity 6000.4.4f1 Linux x64 and are read from that
/// binary's own symbol table; on another build they resolve to the wrong code,
/// so [`Self::known_build`] gates their use.
///
/// # Safety
/// `T` must be the exact signature of the method at `offset`.
unsafe fn resolve<T: Copy>(iface: *mut c_void, offset: usize) -> Option<T> {
    let base = unsafe { module_base(iface) }?;
    let address = base.wrapping_add(offset) as *const c_void;
    if address.is_null() {
        return None;
    }
    // SAFETY: caller guarantees `offset` names a `T`-shaped function.
    Some(unsafe { std::mem::transmute_copy::<*const c_void, T>(&address) })
}

/// Sanity check that the offsets below belong to this Unity build.
///
/// The vtable entry for `XRInputSubsystem::Start` is compared with the offset
/// recovered from the binary: if it matches, every other offset from the same
/// symbol table is trustworthy.
unsafe fn known_build(iface: *mut c_void) -> bool {
    const OFF_START: usize = 0x4e4bf40;
    let base = unsafe { module_base(iface) };
    // SAFETY: `vtable` validates the pointer.
    let vt = match unsafe { vtable(iface) } {
        Some(vt) => vt,
        None => return false,
    };
    let Some(base) = base else { return false };
    for index in 0..12 {
        // SAFETY: reading the first dozen vtable entries.
        let entry = unsafe { *vt.add(index) };
        if (entry as usize).wrapping_sub(base) == OFF_START {
            return true;
        }
    }
    false
}

/// Call a virtual method of the subsystem object (`this` = `iface`).
///
/// # Safety
/// `T` must be the real signature of the method at `index`.
unsafe fn method<T: Copy>(iface: *mut c_void, index: usize) -> Option<T> {
    // SAFETY: `vtable` validates the pointer.
    let vt = unsafe { vtable(iface) }?;
    // SAFETY: caller guarantees `index` is in range and holds a `T`.
    let entry = unsafe { *vt.add(index) };
    if entry.is_null() {
        None
    } else {
        // SAFETY: see above.
        Some(unsafe { std::mem::transmute_copy::<*const c_void, T>(&entry) })
    }
}

// --- installation -----------------------------------------------------------

/// Hand Unity our callback table. Called from the provider's `Initialize`,
/// which is where the reference implementation does it too.
///
/// # Safety
/// `iface` must be the interface pointer Unity passes to `Initialize`.
pub unsafe fn install(iface: *mut c_void) -> Result<(), String> {
    if iface.is_null() {
        return Err("null IUnityXRInputInterface".to_string());
    }
    *IFACE.lock().unwrap_or_else(|e| e.into_inner()) = Some(iface as usize);
    log_slots(iface, 24);

    if !bridge_enabled() {
        return Err("Unity device bridge disabled (set UNITY_OPENXR_SHIM_INPUT=1)".to_string());
    }
    Ok(())
}

/// Second half of the handshake.
///
/// `IUnityXRInputInterface::RegisterInputProvider(this, provider)` needs the
/// subsystem object, which Unity only reveals in the lifecycle `Initialize`.
/// It also hard-requires non-null `FillDeviceDefinition`, `UpdateDeviceState`
/// *and* `HandleEvent`, bailing out silently otherwise.
///
/// # Safety
/// `handle` must be the value Unity passed to the lifecycle `Initialize`.
pub unsafe fn start(handle: *mut c_void) -> Result<(), String> {
    if handle.is_null() {
        return Err("null UnityXRInput handle".to_string());
    }
    *HANDLE.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle as usize);
    if !bridge_enabled() {
        return Err("Unity device bridge disabled (set UNITY_OPENXR_SHIM_INPUT=1)".to_string());
    }
    let Some(iface) = interface() else {
        return Err("input interface was not captured at plugin load".to_string());
    };
    let Some(raw) = slot(iface, 1) else {
        return Err("RegisterInputProvider slot (0x08) is null".to_string());
    };
    type RegisterFn = unsafe extern "C" fn(*mut c_void, *const UnityXRInputProvider) -> i32;
    // SAFETY: slot 0x08 is `RegisterInputProvider(this, const UnityXRInputProvider*)`.
    let register: RegisterFn = unsafe { std::mem::transmute(raw) };
    // SAFETY: `handle` is live and `PROVIDER` is a static table.
    let code = unsafe { register(handle, &PROVIDER) };
    if code == 0 {
        log::info!("[openxr-shim] XRInput: RegisterInputProvider(handle, callbacks) ok");
        Ok(())
    } else {
        Err(format!("RegisterInputProvider returned {code}"))
    }
}

/// Announce a device so it shows up in `UnityEngine.XR.InputDevices`.
///
/// Unity then calls `FillDeviceDefinition` for that id (once) and
/// `UpdateDeviceState` for it every frame, which is exactly the lifecycle
/// `UnityEngine.XR` surfaces as device added / updated.
fn connect(device_id: u32) {
    let (Some(iface), Some(handle)) = (interface(), handle()) else { return };
    // Slot 0x10: `SendInputDeviceConnected(this, deviceId, userPath, name, serial)`.
    let Some(raw) = slot(iface, 2) else {
        log::warn!("[openxr-shim] XRInput: SendInputDeviceConnected slot (0x10) is null");
        return;
    };
    type SendConnectedFn = unsafe extern "C" fn(
        *mut c_void,
        u32,
        *const std::ffi::c_char,
        *const std::ffi::c_char,
        *const std::ffi::c_char,
    ) -> i32;
    // SAFETY: slot 0x10 of the input interface has this exact signature.
    let send: SendConnectedFn = unsafe { std::mem::transmute(raw) };

    // Unity derives the device's `XRNode` from this path, and `XRNode.Head` is
    // what `InputDevices.GetDevicesAtXRNode(XRNode.Head)` looks for. An empty
    // path leaves the headset with no node at all, so `XRInputs.HasHeadset`
    // stays false and Nox.XR keeps the DesktopController instead of its
    // XRController (its priority drops below the desktop one).
    let user_path = match device_id {
        DEVICE_HMD => "/user/head",
        DEVICE_LEFT => "/user/hand/left",
        DEVICE_RIGHT => "/user/hand/right",
        _ => "",
    };
    let name = match device_id {
        DEVICE_HMD => "OpenXR HMD",
        DEVICE_LEFT => "OpenXR Left Controller",
        _ => "OpenXR Right Controller",
    };
    let user_path = std::ffi::CString::new(user_path).unwrap_or_default();
    let name = std::ffi::CString::new(name).unwrap_or_default();
    let serial = std::ffi::CString::new(serial_for(device_id)).unwrap_or_default();
    // SAFETY: all arguments are valid for the duration of the call.
    let code = unsafe {
        send(
            handle,
            device_id,
            user_path.as_ptr(),
            name.as_ptr(),
            serial.as_ptr(),
        )
    };
    log::info!("[openxr-shim] XRInput: SendInputDeviceConnected({device_id}) -> {code}");
}

fn serial_for(device_id: u32) -> String {
    match device_id {
        DEVICE_HMD => "openxr-linux-hmd".to_string(),
        DEVICE_LEFT => "openxr-linux-left".to_string(),
        DEVICE_RIGHT => "openxr-linux-right".to_string(),
        _ => "openxr-linux".to_string(),
    }
}

/// Report a device as gone.
fn disconnect(device_id: u32) {
    let (Some(iface), Some(handle)) = (interface(), handle()) else { return };
    // Slot 0x18: `SendInputDeviceDisconnected(this, deviceId)`.
    let Some(raw) = slot(iface, 3) else {
        log::warn!("[openxr-shim] XRInput: SendInputDeviceDisconnected slot (0x18) is null");
        return;
    };
    type SendDisconnectedFn = unsafe extern "C" fn(*mut c_void, u32) -> i32;
    // SAFETY: slot 0x18 of the input interface takes the handle and a device id.
    let send: SendDisconnectedFn = unsafe { std::mem::transmute(raw) };
    // SAFETY: `handle` is live, the id is a plain integer.
    let code = unsafe { send(handle, device_id) };
    log::info!("[openxr-shim] XRInput: SendInputDeviceDisconnected({device_id}) -> {code}");
}

static CONNECTED: Mutex<bool> = Mutex::new(false);

/// Publish the three devices. Idempotent, so it can be called on every frame
/// while the session is running.
pub fn ensure_connected() {
    if !bridge_enabled() {
        return;
    }
    let mut guard = CONNECTED.lock().unwrap_or_else(|e| e.into_inner());
    if *guard {
        return;
    }
    connect(DEVICE_HMD);
    connect(DEVICE_LEFT);
    connect(DEVICE_RIGHT);
    *guard = true;
}

/// Withdraw every device (session ended).
pub fn disconnect_all() {
    if !bridge_enabled() {
        return;
    }
    let mut guard = CONNECTED.lock().unwrap_or_else(|e| e.into_inner());
    if !*guard {
        return;
    }
    disconnect(DEVICE_HMD);
    disconnect(DEVICE_LEFT);
    disconnect(DEVICE_RIGHT);
    input_state::clear_hands();
    *guard = false;
}

// --- definition / state ------------------------------------------------------
//
// Unity hands us the definition and state objects through the callbacks below.
// Their setters (`DeviceDefinition_SetName`, `DeviceState_SetAxis3DValue`, ...)
// are not vtable entries of the subsystem object, so for now the callbacks only
// log: that proves the whole chain (register -> connect -> fill -> update) and
// tells us which device ids Unity actually asks about.

static FILLED: Mutex<u32> = Mutex::new(0);
static UPDATES: Mutex<u32> = Mutex::new(0);

/// Features each device kind exposes, in the order they will be reported.
fn feature_plan(kind: Kind) -> &'static [(&'static str, u32, &'static str)] {
    match kind {
        Kind::Head => &[
            ("CenterEyePosition", FEATURE_AXIS3D, "CenterEyePosition"),
            ("CenterEyeRotation", FEATURE_ROTATION, "CenterEyeRotation"),
            ("UserPresence", FEATURE_BINARY, "UserPresence"),
            ("TrackingState", FEATURE_DISCRETE_STATES, "TrackingState"),
            // Unity only maps a device to `XRNode.Head` when it carries the
            // regular tracked-device usages; the center-eye ones alone leave it
            // reachable at `XRNode.CenterEye` only, which is not the node
            // `InputDevices.GetDevicesAtXRNode(XRNode.Head)` looks for.
            ("DevicePosition", FEATURE_AXIS3D, "DevicePosition"),
            ("DeviceRotation", FEATURE_ROTATION, "DeviceRotation"),
            ("IsTracked", FEATURE_BINARY, "IsTracked"),
        ],
        Kind::Hand => &[
            ("DevicePosition", FEATURE_AXIS3D, "DevicePosition"),
            ("DeviceRotation", FEATURE_ROTATION, "DeviceRotation"),
            ("IsTracked", FEATURE_BINARY, "IsTracked"),
            ("TrackingState", FEATURE_DISCRETE_STATES, "TrackingState"),
            ("Trigger", FEATURE_AXIS1D, "Trigger"),
            ("TriggerButton", FEATURE_BINARY, "TriggerButton"),
            ("Grip", FEATURE_AXIS1D, "Grip"),
            ("GripButton", FEATURE_BINARY, "GripButton"),
            ("PrimaryButton", FEATURE_BINARY, "PrimaryButton"),
            ("PrimaryTouch", FEATURE_BINARY, "PrimaryTouch"),
            ("SecondaryButton", FEATURE_BINARY, "SecondaryButton"),
            ("SecondaryTouch", FEATURE_BINARY, "SecondaryTouch"),
            ("Primary2DAxis", FEATURE_AXIS2D, "Primary2DAxis"),
            ("Primary2DAxisClick", FEATURE_BINARY, "Primary2DAxisClick"),
            ("Primary2DAxisTouch", FEATURE_BINARY, "Primary2DAxisTouch"),
            ("Secondary2DAxis", FEATURE_AXIS2D, "Secondary2DAxis"),
            ("Secondary2DAxisClick", FEATURE_BINARY, "Secondary2DAxisClick"),
            ("Secondary2DAxisTouch", FEATURE_BINARY, "Secondary2DAxisTouch"),
            ("Thumbrest", FEATURE_BINARY, "Thumbrest"),
            ("MenuButton", FEATURE_BINARY, "MenuButton"),
            ("UserPresence", FEATURE_BINARY, "UserPresence"),
            ("BatteryLevel", FEATURE_AXIS1D, "BatteryLevel"),
        ],
    }
}

/// Device characteristics Unity should advertise.
fn characteristics(kind: Kind, device_id: u32) -> u32 {
    match kind {
        Kind::Head => CHAR_HEAD_MOUNTED | CHAR_TRACKED_DEVICE,
        Kind::Hand if is_left(device_id) => {
            CHAR_HELD_IN_HAND | CHAR_CONTROLLER | CHAR_TRACKED_DEVICE | CHAR_LEFT
        }
        Kind::Hand => {
            CHAR_HELD_IN_HAND | CHAR_CONTROLLER | CHAR_TRACKED_DEVICE | CHAR_RIGHT
        }
    }
}

unsafe extern "C" fn fill_device_definition(
    _handle: *mut c_void,
    _user: *mut c_void,
    device_id: u32,
    definition: *mut c_void,
) {
    let Some(kind) = kind_of(device_id) else {
        return;
    };
    if definition.is_null() {
        return;
    }
    let Some(iface) = interface() else { return };

    let (name, manufacturer, serial) = match device_id {
        DEVICE_HMD => ("OpenXR HMD", "Hactazia", "openxr-linux-hmd"),
        DEVICE_LEFT => ("OpenXR Left Controller", "Hactazia", "openxr-linux-left"),
        _ => ("OpenXR Right Controller", "Hactazia", "openxr-linux-right"),
    };
    // SAFETY: slot 0x40 is `DeviceDefinition_SetName(definition, const char*)`.
    let code_name = call_str(iface, 8, definition, name);
    // SAFETY: slot 0x48 is `DeviceDefinition_SetCharacteristics(definition, uint32)`.
    let code_chars = call_u32(iface, 9, definition, characteristics(kind, device_id));
    // SAFETY: slot 0x50 is `DeviceDefinition_SetManufacturer`.
    let code_manu = call_str(iface, 10, definition, manufacturer);
    // SAFETY: slot 0x58 is `DeviceDefinition_SetSerialNumber`.
    let code_serial = call_str(iface, 11, definition, serial);
    log::info!(
        "[openxr-shim] XRInput: {name} definition codes name={code_name} chars={code_chars} manufacturer={code_manu} serial={code_serial}"
    );

    for (index, (feature, kind_code, usage)) in feature_plan(kind).iter().enumerate() {
        // SAFETY: slot 0x78 is
        // `DeviceDefinition_AddFeatureWithUsage(definition, name, type, usage)`.
        let code = call_feature(iface, 15, definition, feature, *kind_code, usage);
        log::info!(
            "[openxr-shim] XRInput: {name} feature[{index}] {feature} ({usage}) -> {code}"
        );
    }

    let mut count = FILLED.lock().unwrap_or_else(|e| e.into_inner());
    *count += 1;
    log::info!(
        "[openxr-shim] XRInput: FillDeviceDefinition(device {device_id}, def {definition:p}) #{} characteristics={:#x}",
        *count,
        characteristics(kind, device_id)
    );
    drop(count);

    // Unity queues the device on `SendInputDeviceConnected` and only materialises
    // it once its definition exists, but the first notification necessarily
    // happens before any definition. Only a second kind-0 notification makes
    // Unity build the device (kind 2 and disconnect/fresh-connect both leave the
    // device unusable), at the cost of Unity logging the duplicate-connection
    // warning.
    if announce_again(device_id) {
        log::info!("[openxr-shim] XRInput: re-announcing device {device_id} after definition");
        connect(device_id);
    }
}

/// `IUnityXRInputInterface` slot 0x20: `(handle, deviceId)`, queue kind 2.
///
/// Kept because it documents the notification kinds: `SendInputDeviceConnected`
/// pushes kind 0, this pushes kind 2, slot 0x28 pushes kind 3 for every device.
/// Only kind 0 creates a device, so this is not used - it is here so the next
/// reader does not have to rediscover it.
#[allow(dead_code)]
fn notify_definition_ready(device_id: u32) {
    let (Some(iface), Some(handle)) = (interface(), handle()) else { return };
    let Some(raw) = slot(iface, 4) else {
        log::warn!("[openxr-shim] XRInput: definition-ready slot (0x20) is null");
        return;
    };
    type NotifyFn = unsafe extern "C" fn(*mut c_void, u32) -> i32;
    // SAFETY: slot 0x20 takes the handle and a device id.
    let notify: NotifyFn = unsafe { std::mem::transmute(raw) };
    // SAFETY: `handle` is live, the id is a plain integer.
    let code = unsafe { notify(handle, device_id) };
    log::info!("[openxr-shim] XRInput: definition-ready notification({device_id}) -> {code}");
}

/// First call per device returns true, later ones false.
fn announce_again(device_id: u32) -> bool {
    static SEEN: Mutex<u32> = Mutex::new(0);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let bit = 1u32 << (device_id % 31);
    if *seen & bit != 0 {
        return false;
    }
    *seen |= bit;
    true
}

/// Call `slot(iface, index)(object, const char*)`.
unsafe fn call_str(iface: *mut c_void, index: usize, object: *mut c_void, value: &str) -> i32 {
    let Some(f) = (unsafe {
        fn_at::<unsafe extern "C" fn(*mut c_void, *const std::ffi::c_char) -> i32>(iface, index)
    }) else {
        return -1;
    };
    if let Ok(text) = std::ffi::CString::new(value) {
        // SAFETY: `text` outlives the call.
        return unsafe { f(object, text.as_ptr()) };
    }
    -1
}

/// Call `slot(iface, index)(object, uint32)`.
unsafe fn call_u32(iface: *mut c_void, index: usize, object: *mut c_void, value: u32) -> i32 {
    let Some(f) = (unsafe {
        fn_at::<unsafe extern "C" fn(*mut c_void, u32) -> i32>(iface, index)
    }) else {
        return -1;
    };
    // SAFETY: plain integer argument.
    unsafe { f(object, value) }
}

/// `DeviceDefinition_AddFeatureWithUsage(object, name, type, usage)`.
unsafe fn call_feature(
    iface: *mut c_void,
    index: usize,
    object: *mut c_void,
    name: &str,
    kind_code: u32,
    usage: &str,
) -> i32 {
    type FeatureFn = unsafe extern "C" fn(
        *mut c_void,
        *const std::ffi::c_char,
        u32,
        *const std::ffi::c_char,
    ) -> i32;
    let Some(f) = (unsafe { fn_at::<FeatureFn>(iface, index) }) else {
        return -1;
    };
    let (Ok(name), Ok(usage)) = (
        std::ffi::CString::new(name),
        std::ffi::CString::new(usage),
    ) else {
        return -1;
    };
    // SAFETY: both strings outlive the call.
    unsafe { f(object, name.as_ptr(), kind_code, usage.as_ptr()) }
}

unsafe extern "C" fn update_device_state(
    _handle: *mut c_void,
    _user: *mut c_void,
    device_id: u32,
    _update_type: i32,
    state: *mut c_void,
) {
    let Some(kind) = kind_of(device_id) else {
        return;
    };
    if state.is_null() {
        return;
    }
    let Some(iface) = interface() else { return };
    let snapshot = input_state::get();

    match kind {
        Kind::Head => {
            // Feature order: 0 CenterEyePosition, 1 CenterEyeRotation,
            // 2 UserPresence, 3 TrackingState, 4 DevicePosition,
            // 5 DeviceRotation, 6 IsTracked.
            set_axis3d(iface, state, 0, snapshot.head_position);
            set_rotation(iface, state, 1, snapshot.head_rotation);
            set_binary(iface, state, 2, snapshot.head_tracked);
            // `kUnityXRInputTrackingStatePosition|Rotation` when tracked.
            set_discrete(iface, state, 3, if snapshot.head_tracked { 3 } else { 0 });
            set_axis3d(iface, state, 4, snapshot.head_position);
            set_rotation(iface, state, 5, snapshot.head_rotation);
            set_binary(iface, state, 6, snapshot.head_tracked);
        }
        Kind::Hand => {
            let hand = if is_left(device_id) {
                snapshot.left
            } else {
                snapshot.right
            };
            // Feature order matches `feature_plan(Kind::Hand)` index for index.
            set_axis3d(iface, state, 0, hand.position);
            set_rotation(iface, state, 1, hand.rotation);
            set_binary(iface, state, 2, hand.tracked);
            set_discrete(iface, state, 3, if hand.tracked { 3 } else { 0 });
            set_axis1d(iface, state, 4, hand.trigger);
            set_binary(iface, state, 5, hand.trigger_button);
            set_axis1d(iface, state, 6, hand.grip);
            set_binary(iface, state, 7, hand.grip_button);
            set_binary(iface, state, 8, hand.primary);
            set_binary(iface, state, 9, hand.primary_touch);
            set_binary(iface, state, 10, hand.secondary);
            set_binary(iface, state, 11, hand.secondary_touch);
            set_axis2d(iface, state, 12, hand.joystick);
            set_binary(iface, state, 13, hand.joystick_click);
            set_binary(iface, state, 14, hand.joystick_touch);
            set_axis2d(iface, state, 15, hand.secondary_joystick);
            set_binary(iface, state, 16, hand.secondary_joystick_click);
            set_binary(iface, state, 17, hand.secondary_joystick_touch);
            set_binary(iface, state, 18, hand.thumbrest);
            set_binary(iface, state, 19, hand.menu);
            set_binary(iface, state, 20, hand.user_presence);
            set_axis1d(iface, state, 21, 1.0);

            log_hand_input(device_id, &hand);
        }
    }

    let mut count = UPDATES.lock().unwrap_or_else(|e| e.into_inner());
    *count += 1;
    if *count <= 3 || count.is_multiple_of(1000) {
        log::info!(
            "[openxr-shim] XRInput: UpdateDeviceState({device_id}) head_tracked={} head_pos={:?} hand(L)tracked={} (#{})",
            snapshot.head_tracked,
            snapshot.head_position,
            snapshot.left.tracked,
            *count
        );
    }
}

/// Logs controller state transitions so a binding that never delivers a value
/// is visible in the log without a debugger attached.
fn log_hand_input(device_id: u32, hand: &input_state::HandState) {
    static LAST: Mutex<[(i64, i64); 4]> = Mutex::new([(i64::MIN, 0); 4]);
    static LINES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    let buttons = (hand.tracked as u32)
        | (hand.trigger_button as u32) << 1
        | (hand.grip_button as u32) << 2
        | (hand.primary as u32) << 3
        | (hand.primary_touch as u32) << 4
        | (hand.secondary as u32) << 5
        | (hand.secondary_touch as u32) << 6
        | (hand.joystick_click as u32) << 7
        | (hand.joystick_touch as u32) << 8
        | (hand.thumbrest as u32) << 9
        | (hand.menu as u32) << 10;
    let quantise = |value: f32| (value * 4.0).round() as i64;
    let signature = (buttons as i64) << 40
        | (quantise(hand.trigger) & 0xff) << 32
        | (quantise(hand.grip) & 0xff) << 24
        | (quantise(hand.joystick[0]) & 0xff) << 16
        | (quantise(hand.joystick[1]) & 0xff) << 8;

    let slot = (device_id % 4) as usize;
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last[slot].0 == signature {
            return;
        }
        last[slot] = (signature, 0);
    }
    let line = LINES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if line >= 4000 {
        return;
    }
    log::info!(
        "[openxr-shim] XRInput state {device_id}: tracked={} trigger={:.2}/{} grip={:.2}/{} primary={}/{} secondary={}/{} stick=({:.2},{:.2}) click={} touch={} thumbrest={} menu={}",
        hand.tracked,
        hand.trigger,
        hand.trigger_button,
        hand.grip,
        hand.grip_button,
        hand.primary,
        hand.primary_touch,
        hand.secondary,
        hand.secondary_touch,
        hand.joystick[0],
        hand.joystick[1],
        hand.joystick_click,
        hand.joystick_touch,
        hand.thumbrest,
        hand.menu
    );
}

/// `DeviceState_SetBinaryValue(state, index, bool)` (slot 0x90).
unsafe fn set_binary(iface: *mut c_void, state: *mut c_void, index: u32, value: bool) {
    let Some(f) = (unsafe {
        fn_at::<unsafe extern "C" fn(*mut c_void, u32, bool) -> i32>(iface, 18)
    }) else {
        return;
    };
    // SAFETY: index is a feature index we registered ourselves.
    unsafe { f(state, index, value) };
}

/// `DeviceState_SetDiscreteStateValue(state, index, uint32)` (slot 0x98).
unsafe fn set_discrete(iface: *mut c_void, state: *mut c_void, index: u32, value: u32) {
    let Some(f) = (unsafe {
        fn_at::<unsafe extern "C" fn(*mut c_void, u32, u32) -> i32>(iface, 19)
    }) else {
        return;
    };
    // SAFETY: see `set_binary`.
    unsafe { f(state, index, value) };
}

/// `DeviceState_SetAxis1DValue(state, index, float)` (slot 0xa0).
unsafe fn set_axis1d(iface: *mut c_void, state: *mut c_void, index: u32, value: f32) {
    let Some(f) = (unsafe {
        fn_at::<unsafe extern "C" fn(*mut c_void, u32, f32) -> i32>(iface, 20)
    }) else {
        return;
    };
    // SAFETY: see `set_binary`.
    unsafe { f(state, index, value) };
}

/// `UnityXRVector2`, passed by value as two floats.
#[repr(C)]
#[derive(Clone, Copy)]
struct Vector2 {
    x: f32,
    y: f32,
}

/// `DeviceState_SetAxis2DValue(state, index, UnityXRVector2)` (slot 0xa8).
unsafe fn set_axis2d(iface: *mut c_void, state: *mut c_void, index: u32, value: [f32; 2]) {
    let Some(f) = (unsafe {
        fn_at::<unsafe extern "C" fn(*mut c_void, u32, Vector2) -> i32>(iface, 21)
    }) else {
        return;
    };
    // Thumbstick axes already use Unity's left-handed X/Y convention.
    unsafe { f(state, index, Vector2 { x: value[0], y: value[1] }) };
}

/// `UnityXRVector3`: three f32 passed **by value**.
///
/// The ABI matters: a 12-byte aggregate travels in `xmm0` (x, y) + `xmm1` (z),
/// not in three separate float registers. Passing `x, y, z` as three `f32`
/// arguments silently dropped `y` and shifted `z` into its place, which is why
/// the head pose read back as `(x, 0, y)` and the avatar stayed on the floor.
#[repr(C)]
#[derive(Clone, Copy)]
struct Vector3 {
    x: f32,
    y: f32,
    z: f32,
}

/// `Quaternion`, passed by value in `xmm0` (x, y) + `xmm1` (z, w).
#[repr(C)]
#[derive(Clone, Copy)]
struct Quaternion {
    x: f32,
    y: f32,
    z: f32,
    w: f32,
}

/// `DeviceState_SetAxis3DValue(state, index, UnityXRVector3)` (slot 0xb0).
unsafe fn set_axis3d(iface: *mut c_void, state: *mut c_void, index: u32, value: [f32; 3]) {
    let Some(f) = (unsafe {
        fn_at::<unsafe extern "C" fn(*mut c_void, u32, Vector3) -> i32>(iface, 22)
    }) else {
        return;
    };
    // OpenXR is right-handed, Unity left-handed: negate Z (same as the reference
    // plugin, which does `fneg` on the Z component before the call).
    let converted = Vector3 {
        x: value[0],
        y: value[1],
        z: -value[2],
    };
    // SAFETY: see `set_binary`.
    unsafe { f(state, index, converted) };
}

/// `DeviceState_SetRotationValue(state, index, Quaternion)` (slot 0xb8).
unsafe fn set_rotation(iface: *mut c_void, state: *mut c_void, index: u32, value: [f32; 4]) {
    let Some(f) = (unsafe {
        fn_at::<unsafe extern "C" fn(*mut c_void, u32, Quaternion) -> i32>(iface, 23)
    }) else {
        return;
    };
    // Right-handed to left-handed: negate X and Y, keep Z and W, exactly like
    // `fneg s0/s1` in the reference implementation.
    let converted = Quaternion {
        x: -value[0],
        y: -value[1],
        z: value[2],
        w: value[3],
    };
    // SAFETY: see `set_binary`.
    unsafe { f(state, index, converted) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_ids_map_to_the_right_kind() {
        assert!(matches!(kind_of(DEVICE_HMD), Some(Kind::Head)));
        assert!(matches!(kind_of(DEVICE_LEFT), Some(Kind::Hand)));
        assert!(matches!(kind_of(DEVICE_RIGHT), Some(Kind::Hand)));
        assert!(kind_of(0).is_none());
        assert!(kind_of(99).is_none());
    }

    #[test]
    fn hands_are_told_apart() {
        assert!(is_left(DEVICE_LEFT));
        assert!(!is_left(DEVICE_RIGHT));
        assert!(!is_left(DEVICE_HMD));
    }

    #[test]
    fn hands_expose_every_controller_feature() {
        let plan = feature_plan(Kind::Hand);
        let at = |index: usize| plan[index];
        assert_eq!(at(4), ("Trigger", FEATURE_AXIS1D, "Trigger"));
        assert_eq!(at(5), ("TriggerButton", FEATURE_BINARY, "TriggerButton"));
        assert_eq!(at(6), ("Grip", FEATURE_AXIS1D, "Grip"));
        assert_eq!(at(7), ("GripButton", FEATURE_BINARY, "GripButton"));
        assert_eq!(at(8), ("PrimaryButton", FEATURE_BINARY, "PrimaryButton"));
        assert_eq!(at(10), ("SecondaryButton", FEATURE_BINARY, "SecondaryButton"));
        assert_eq!(at(12), ("Primary2DAxis", FEATURE_AXIS2D, "Primary2DAxis"));
        assert_eq!(at(18), ("Thumbrest", FEATURE_BINARY, "Thumbrest"));
        assert_eq!(at(19), ("MenuButton", FEATURE_BINARY, "MenuButton"));
        assert_eq!(at(21), ("BatteryLevel", FEATURE_AXIS1D, "BatteryLevel"));
        assert_eq!(plan.len(), 22);
    }

    #[test]
    fn provider_struct_offsets_match_the_reference_abi() {
        // The offsets are the whole point of this module: a shifted callback
        // table makes Unity call garbage.
        assert_eq!(std::mem::offset_of!(UnityXRInputProvider, user_data), 0x00);
        assert_eq!(std::mem::offset_of!(UnityXRInputProvider, update), 0x08);
        assert_eq!(
            std::mem::offset_of!(UnityXRInputProvider, fill_device_definition),
            0x10
        );
        assert_eq!(
            std::mem::offset_of!(UnityXRInputProvider, update_device_state),
            0x20
        );
        assert_eq!(
            std::mem::offset_of!(UnityXRInputProvider, send_haptic_impulse),
            0x38
        );
        assert_eq!(
            std::mem::offset_of!(UnityXRInputProvider, query_tracking_origin_mode),
            0x58
        );
        assert_eq!(
            std::mem::offset_of!(UnityXRInputProvider, update_device_state_at_time),
            0x70
        );
        assert_eq!(std::mem::size_of::<UnityXRInputProvider>(), 0x78);
    }
}
