//! FFI wiring: every Unity entry point delegates to the [`Shim`] state machine.
//!
//! Nothing here contains logic — this module only translates C types to Rust
//! types, calls the shim, and translates back. That is what makes the unit
//! tests meaningful: they exercise the same code paths Unity triggers.

use std::ffi::{c_char, c_void, CString};
use std::os::raw::c_int;
use std::sync::Mutex;

use crate::live::with_live;
use crate::runtime::OpenXrRuntime;
use crate::shim::Shim;
use crate::state::{cstr, state, NativeEvent};

static SHIM: Mutex<Option<Shim<2>>> = Mutex::new(None);

/// Run `f` with the shim, creating it lazily.
fn with_shim<R>(f: impl FnOnce(&mut Shim<2>) -> R, _default: R) -> R {
    crate::state::init_logging();
    let mut guard = SHIM.lock().unwrap_or_else(|e| e.into_inner());
    let shim = guard.get_or_insert_with(Shim::<2>::new);
    f(shim)
}

/// True once a session exists; used by composition-layer entry points that have
/// no meaningful answer before `xrCreateSession`.
pub fn has_session() -> bool {
    with_shim(|sh| sh.session().is_some(), false)
}

/// `messagepump_RegisterPollEventCallback` / `Unregister...`.
///
/// # Safety
/// `cb` must be null or a valid `PollEventCallback` function pointer.
#[no_mangle]
pub unsafe extern "C" fn messagepump_RegisterPollEventCallback(cb: *const c_void) {
    let cb: Option<crate::state::PollEventCallback> = if cb.is_null() {
        None
    } else {
        // SAFETY: Unity passes a function pointer matching this signature.
        Some(unsafe { std::mem::transmute::<*const c_void, crate::state::PollEventCallback>(cb) })
    };
    state().poll_event_cb = cb;
}

#[no_mangle]
pub extern "C" fn messagepump_UnregisterPollEventCallback() {
    state().poll_event_cb = None;
}

/// Forward queued `NativeEvent`s to Unity's `ReceiveNativeEvent`.
///
/// Unity registers the callback in `RegisterOpenXRCallbacks()`, which happens
/// *after* `Internal_InitializeSession()`; events raised before that must stay
/// queued (they are flushed by `NativeConfig_SetCallbacks`) instead of being
/// dropped.
pub(crate) fn flush_events() {
    let cb = { state().receive_native_event };
    let Some(cb) = cb else {
        return;
    };
    let events = with_shim(|s| s.drain_events(), Vec::new());
    for e in events {
        cb(e.event as i32, e.payload);
    }
}

fn set_last_error_from_shim() {
    let err = with_shim(|s| s.last_error.clone(), None);
    if let Some(msg) = err {
        crate::state::set_error(msg);
    }
}

// ---------------------------------------------------------------------------
// session_* — lifecycle
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn session_InitializeSession() -> bool {
    let ok = with_live(
        |rt| {
            with_shim(
                |s| {
                    if !s.initialize(rt, "Unity") {
                        return false;
                    }
                    s.system().is_some() || s.get_system(rt)
                },
                false,
            )
        },
        false,
    );
    flush_events();
    set_last_error_from_shim();
    ok
}

#[no_mangle]
pub extern "C" fn session_GetSystem() -> bool {
    let ok = with_live(|rt| with_shim(|s| s.get_system(rt), false), false);
    flush_events();
    set_last_error_from_shim();
    ok
}

#[no_mangle]
pub extern "C" fn session_SystemReady() -> bool {
    with_shim(|s| s.system().is_some(), false)
}

#[no_mangle]
pub extern "C" fn session_CreateSessionIfNeeded() -> bool {
    let ok = guarded(false, || {
        with_live(
            |rt| with_shim(|s| s.create_session_if_needed(rt), false),
            false,
        )
    });
    flush_events();
    set_last_error_from_shim();
    ok
}

#[no_mangle]
pub extern "C" fn session_BeginSession() {
    guarded((), || {
        with_live(|rt| with_shim(|s| s.begin_session(rt), false), false);
        flush_events();
    });
}

#[no_mangle]
pub extern "C" fn session_EndSession() {
    guarded((), || {
        with_live(|rt| with_shim(|s| s.end_session(rt), false), false);
        flush_events();
    });
}

#[no_mangle]
pub extern "C" fn session_DestroySession() {
    with_live(|rt| with_shim(|s| s.destroy_session(rt), false), false);
    flush_events();
}

/// # Safety
/// `old_state`/`new_state` must be null or point to writable `c_int`.
#[no_mangle]
pub unsafe extern "C" fn session_GetSessionState(old_state: *mut c_int, new_state: *mut c_int) {
    let current = with_shim(|s| s.state.as_raw(), 0);
    if !old_state.is_null() {
        *old_state = current;
    }
    if !new_state.is_null() {
        *new_state = current;
    }
}

// ---------------------------------------------------------------------------
// Frame loop + real event pump (stage 2)
// ---------------------------------------------------------------------------

/// Unity's `XRDisplaySubsystem` frame step. Ordering is enforced by the shim.
#[no_mangle]
pub extern "C" fn session_RenderFrame() -> bool {
    let ok = with_live(|rt| with_shim(|s| s.render_frame(rt), false), false);
    set_last_error_from_shim();
    ok
}

/// Graphics-thread `PopulateNextFrameDesc`: `wait → begin → locate`.
///
/// Called from the XR display provider, not from Unity's C# layer. Like Unity's
/// own plugin this runs unconditionally: SteamVR only advances the session to
/// VISIBLE once the app starts waiting for frames.
pub fn populate_frame() -> bool {
    note_frame_thread("populate");
    guarded(false, || {
        with_live(|rt| with_shim(|s| s.populate_frame(rt), false), false)
    })
}

/// Log whenever the frame loop moves to another thread.
///
/// OpenXR requires the session handle to be externally synchronised, and
/// SteamVR's runtime is not thread safe. If Unity ever calls the graphics
/// callbacks from two different threads, the runtime faults inside a null
/// function pointer — so this is worth knowing about.
fn note_frame_thread(phase: &str) {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: `gettid` takes no arguments and cannot fail.
    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as u64;
    let previous = LAST.swap(tid, std::sync::atomic::Ordering::Relaxed);
    if n < 3 || (previous != 0 && previous != tid) {
        log::info!("[openxr-shim] frame thread: {phase} #{n} on tid {tid} (previous {previous})");
    }
}

/// Whether the runtime asked for a frame this cycle (`xrWaitFrame`).
pub fn session_should_render() -> bool {
    with_shim(|s| s.should_render(), true)
}

/// True once the session is visible/focused.
pub fn session_render_ready() -> bool {
    with_shim(|s| s.is_render_ready(), false)
}

/// Raw `XrSessionState` (diagnostics only).
pub fn session_state_raw() -> i32 {
    with_shim(|s| s.state_raw(), -1)
}

/// Last error as a printable string (diagnostics only).
pub fn last_error_string() -> Option<String> {
    crate::state::state()
        .last_error
        .as_ref()
        .map(|c| c.to_string_lossy().into_owned())
}

/// Graphics-thread `SubmitCurrentFrame`: blit the eye textures and end the frame.
pub fn submit_frame() -> bool {
    note_frame_thread("submit");
    let ok = guarded(false, || {
        with_live(|rt| with_shim(|s| s.submit_frame(rt), false), false)
    });
    set_last_error_from_shim();
    ok
}

/// `messagepump_PumpMessageLoop`: really drains `xrPollEvent`.
#[no_mangle]
pub extern "C" fn messagepump_PumpMessageLoop() {
    let (polled, unity_events) = with_live(
        |rt| {
            with_shim(
                |s| {
                    let out = s.pump(rt);
                    (out.polled, out.unity)
                },
                (Vec::new(), Vec::new()),
            )
        },
        (Vec::new(), Vec::new()),
    );

    // Extension events → PollEventRouter (dimming, interaction profile, ...).
    // Snapshot the callbacks and drop the `STATE` guard first: these callbacks
    // re-enter the shim, which must not happen while the state mutex is held.
    let poll_cb = { state().poll_event_cb };
    if let Some(cb) = poll_cb {
        for ev in polled {
            let raw = match ev {
                crate::runtime::RuntimeEvent::Other(ty) => ty,
                crate::runtime::RuntimeEvent::SessionStateChanged(_) => 18, // EVENT_DATA_SESSION_STATE_CHANGED
                crate::runtime::RuntimeEvent::InteractionProfileChanged => 52,
            };
            // Unity reads `eventData->type`; the payload layout is runtime-owned.
            let mut header = [0u32; 4];
            header[0] = raw;
            cb(header.as_mut_ptr() as *mut c_void);
        }
    }

    // Session state changes → ReceiveNativeEvent.
    let native_cb = { state().receive_native_event };
    if let Some(cb) = native_cb {
        for e in unity_events {
            cb(e.event as i32, e.payload);
        }
    }
}

// ---------------------------------------------------------------------------
// Tracking (controllers / trackers)
// ---------------------------------------------------------------------------

/// App-space pose; `OpenXRInputProvider_GetAppSpace` and its variants rely on
/// this for hand/controller tracking.
fn app_space(out_space: *mut u64, out_time: *mut i64) -> bool {
    let res = with_live(|rt| with_shim(|s| s.locate_app_space(rt), None), None);
    match res {
        Some((_pose, time)) => {
            unsafe {
                if !out_space.is_null() {
                    *out_space = 1;
                }
                if !out_time.is_null() {
                    *out_time = time;
                }
            }
            true
        }
        None => {
            unsafe {
                if !out_space.is_null() {
                    *out_space = 0;
                }
                if !out_time.is_null() {
                    *out_time = 0;
                }
            }
            false
        }
    }
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_GetAppSpace(out_space: *mut u64) -> bool {
    app_space(out_space, std::ptr::null_mut())
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_GetPredictedDisplayTime(out_time: *mut i64) -> bool {
    app_space(std::ptr::null_mut(), out_time)
}

#[no_mangle]
pub extern "C" fn OpenXRInputProvider_GetAppSpaceAndPredictedDisplayTime(
    out_space: *mut u64,
    out_time: *mut i64,
) -> bool {
    app_space(out_space, out_time)
}

/// # Safety
/// `out_session` must be null or point to a writable `u64`.
#[no_mangle]
pub unsafe extern "C" fn OpenXRInputProvider_GetXRSession(out_session: *mut u64) -> bool {
    let s = with_shim(|sh| sh.session().map(|h| h.0), None);
    if !out_session.is_null() {
        *out_session = s.unwrap_or(0);
    }
    s.is_some()
}

// ---------------------------------------------------------------------------
// Small session helpers Unity calls around the lifecycle
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn session_RequestOpenXRApiVersion(major: u32, minor: u32, patch: u32) {
    state().api_version = (major, minor, patch);
}

#[no_mangle]
pub extern "C" fn session_SetSuccessfullyInitialized(_value: bool) {}

#[no_mangle]
pub extern "C" fn session_GetSoftRestartLoopAtInitialization() -> bool {
    false
}

#[no_mangle]
pub extern "C" fn session_SetSoftRestartLoopAtInitialization(_value: bool) {}

#[no_mangle]
pub extern "C" fn session_RequestExitSession() {
    with_shim(|s| s.emit_request_exit(), ());
    flush_events();
}

/// Returns the last error as a NUL-terminated string Unity can marshal.
///
/// # Safety
/// `out_error` must be null or point to a writable pointer. The returned string
/// stays valid until the next call on the same thread.
#[no_mangle]
pub unsafe extern "C" fn session_GetLastError(out_error: *mut *const c_char) -> bool {
    thread_local! {
        static LAST: std::cell::RefCell<CString> = std::cell::RefCell::new(CString::default());
    }
    let msg = state()
        .last_error
        .clone()
        .unwrap_or_else(|| CString::new("").unwrap());
    LAST.with(|slot| {
        *slot.borrow_mut() = msg;
        if !out_error.is_null() {
            *out_error = slot.borrow().as_ptr();
        }
    });
    true
}

#[no_mangle]
pub extern "C" fn main_LoadOpenXRLibrary() -> bool {
    // Unity refuses `RegisterProvider` (kUnitySubsystemErrorCodeFailure) unless
    // XR is actually starting, so the attempt made from `UnityPluginLoad` —
    // which can be a bare `DllImport` load, e.g. from an editor menu — is
    // replayed here, the first moment Unity accepts it.
    if !crate::xr_display::is_registered() {
        let interfaces = crate::unity_vulkan::unity_interfaces();
        if interfaces.is_null() {
            log::warn!("[openxr-shim] main_LoadOpenXRLibrary: no IUnityInterfaces recorded yet");
        } else {
            match unsafe { crate::xr_display::register(interfaces) } {
                Ok(()) => log::info!("[openxr-shim] display provider registered during XR startup"),
                Err(error) => {
                    log::error!("[openxr-shim] display provider rejected at XR startup: {error}")
                }
            }
        }
    }

    // A headset in standby still exposes a runtime, so this only fails when no
    // VR stack is installed at all. Saying so here keeps the failure readable
    // and lets Unity stay on the desktop instead of raising a cryptic subsystem
    // error later.
    if crate::loader::adopted().is_none() {
        let mut last = String::from("no candidate path");
        let mut loaded = None;
        for path in crate::loader::resolve_order() {
            match crate::loader::adopt(&path) {
                Ok(()) => {
                    loaded = Some(path);
                    break;
                }
                Err(error) => last = error,
            }
        }
        match loaded {
            Some(path) => log::info!("[openxr-shim] OpenXR runtime: {path}"),
            None => {
                log::warn!("[openxr-shim] no VR available ({last}); staying on the desktop");
                return false;
            }
        }
    }
    true
}

#[no_mangle]
pub extern "C" fn main_UnloadOpenXRLibrary() {
    crate::xr_display::mark_unregistered();
}

/// Register the display provider on demand, from managed code.
///
/// Unity only accepts `RegisterProvider` once the managed subsystem descriptors
/// exist (otherwise it answers `kUnitySubsystemErrorCodeFailure` with
/// "failed to find any matching lifecycle providers"). The OpenXR loader calls
/// this right before it creates the `OpenXR Display` subsystem.
///
/// Returns `0` (kUnitySubsystemErrorCodeSuccess) on success, `1` otherwise.
#[no_mangle]
pub extern "C" fn unity_openxr_RegisterDisplay() -> i32 {
    if crate::xr_display::is_registered() {
        return 0;
    }
    let interfaces = crate::unity_vulkan::unity_interfaces();
    if interfaces.is_null() {
        log::warn!("[openxr-shim] RegisterDisplay: no IUnityInterfaces recorded yet");
        return 1;
    }
    match unsafe { crate::xr_display::register(interfaces) } {
        Ok(()) => 0,
        Err(error) => {
            log::error!("[openxr-shim] RegisterDisplay: {error}");
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Runtime identity (now backed by the live runtime)
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn NativeConfig_GetRuntimeName() -> *const c_char {
    thread_local! {
        static RUNTIME_NAME_BUF: std::cell::RefCell<CString> =
            std::cell::RefCell::new(CString::default());
    }
    let name = with_live(|rt| rt.runtime_name().to_owned(), String::new());
    RUNTIME_NAME_BUF.with(|slot| {
        *slot.borrow_mut() = CString::new(name).unwrap_or_default();
        slot.borrow().as_ptr()
    })
}

#[no_mangle]
pub extern "C" fn unity_ext_GetAvailableExtensionCount() -> u32 {
    with_live(|rt| rt.available_extensions().len() as u32, 0)
}

/// # Safety
/// `out_name` must be null or point to a writable pointer.
#[no_mangle]
pub unsafe extern "C" fn unity_ext_GetAvailableExtensionName(
    index: u32,
    out_name: *mut *const c_char,
) -> bool {
    thread_local! {
        static NAME: std::cell::RefCell<CString> = std::cell::RefCell::new(CString::default());
    }
    let name = with_live(
        |rt| rt.available_extensions().get(index as usize).cloned(),
        None,
    );
    let Some(name) = name else {
        return false;
    };
    NAME.with(|slot| {
        *slot.borrow_mut() = CString::new(name).unwrap_or_default();
        if !out_name.is_null() {
            // SAFETY: the caller passed a writable out-parameter.
            unsafe {
                *out_name = slot.borrow().as_ptr();
            }
        }
    });
    true
}

// Ensure the NativeEvent import is used even when features are trimmed.
const _: fn(NativeEvent) = |_| {};
const _: fn(*const c_char) -> Option<&'static str> = |p| unsafe { cstr(p) };

// --- Stage 7: swapchain image hand-off -------------------------------------

/// Describe the swapchain image Unity should render into.
///
/// Unity has no public native API to build a `Texture` from a `VkImage`, so the
/// shim publishes the raw handles and lets the C# graphics thread blit with
/// `OpenXRLayerUtility.WriteToRenderTexture`.
///
/// # Safety
/// `out_image`/`out_width`/`out_height` must be null or writable; `out_image`
/// receives a `VkImage`, not a Unity `Texture`.
#[no_mangle]
pub unsafe extern "C" fn unity_openxr_GetSwapchainImage(
    eye: c_int,
    out_image: *mut u64,
    out_width: *mut u32,
    out_height: *mut u32,
) -> bool {
    use crate::texture_handoff::Handoff;

    let handoff = crate::live::current_handoff(eye.max(0) as usize);
    match handoff {
        Handoff::Copy(img) => {
            if !out_image.is_null() {
                *out_image = img.image;
            }
            if !out_width.is_null() {
                *out_width = img.width;
            }
            if !out_height.is_null() {
                *out_height = img.height;
            }
            true
        }
        Handoff::Nothing => false,
    }
}

/// Colour format of the swapchain images (`VkFormat`).
#[no_mangle]
pub extern "C" fn unity_openxr_GetSwapchainImageFormat() -> i32 {
    crate::live::current_handoff_format()
}

// --- Display textures (Unity's VR render targets) ---------------------------

use crate::textures::{RenderTextureId, TextureRegistry, UnityXRRenderTextureDesc};
use std::sync::Mutex as DisplayMutex;

static TEXTURES: DisplayMutex<Option<TextureRegistry>> = DisplayMutex::new(None);

fn with_textures<R>(f: impl FnOnce(&mut TextureRegistry) -> R) -> R {
    let mut guard = TEXTURES.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(TextureRegistry::new))
}

/// `Display_CreateTexture`: register a texture Unity wants to render into.
///
/// Returns `false` on an invalid descriptor instead of handing back a broken
/// render target, which Unity would then render into blindly.
///
/// # Safety
/// `out_id` must be null or point to a writable `u32`.
#[no_mangle]
pub unsafe extern "C" fn Display_CreateTexture(
    desc: UnityXRRenderTextureDesc,
    out_id: *mut RenderTextureId,
) -> bool {
    match with_textures(|reg| reg.create(&desc)) {
        Ok(entry) => {
            if !out_id.is_null() {
                *out_id = entry.id;
            }
            crate::shim_debug!(
                "Display_CreateTexture {}x{} -> id {} ({}owned)",
                entry.width,
                entry.height,
                entry.id,
                if entry.unity_owned {
                    "unity-"
                } else {
                    "caller-"
                }
            );
            true
        }
        Err(reason) => {
            crate::shim_debug!("Display_CreateTexture rejected: {reason}");
            false
        }
    }
}

/// `Display_DestroyTexture`: forget a previously created texture.
#[no_mangle]
pub extern "C" fn Display_DestroyTexture(texture_id: RenderTextureId) -> bool {
    with_textures(|reg| reg.destroy(texture_id))
}

/// Number of live Unity textures (diagnostics / tests).
pub fn display_texture_count() -> usize {
    with_textures(|reg| reg.len())
}

/// Lowest-id live Unity texture, described for the blit engine.
pub fn first_color_texture() -> Option<crate::textures::BlitSource> {
    let entry = with_textures(|reg| reg.first())?;
    // Unity owns the VkImage; without it there is nothing to copy from.
    if entry.image == 0 {
        return None;
    }
    Some(crate::textures::BlitSource {
        image: entry.image,
        width: entry.width,
        height: entry.height,
        // Unity's color format enum is not a VkFormat; the swapchain format is
        // authoritative for the compatibility check.
        format: 0,
    })
}

/// Reset texture state on session teardown.
pub fn reset_textures() {
    with_textures(|reg| reg.clear());
}

// --- Panic barrier ---------------------------------------------------------

/// Run `f`, turning any panic into `default` instead of unwinding into Unity.
///
/// A Rust panic that crosses an `extern "C"` boundary is undefined behaviour and
/// in practice aborts the whole editor (`SIGSEGV` with `si_code = SI_USER` in
/// `coredumpctl`, caught by Unity's burst signal handler). Unity cannot survive
/// that, so every entry point that does real work must be guarded.
pub fn guarded<R>(default: R, f: impl FnOnce() -> R) -> R {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|payload| {
        let msg = payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".to_string());
        // Report once, on stderr, so `UNITY_OPENXR_SHIM_DEBUG=1` shows it.
        crate::shim_debug!("panic in FFI entry point caught: {msg}");
        log::error!("[openxr-shim] panic caught at the C ABI boundary: {msg}");
        default
    })
}

// --- Diagnostics toggle ----------------------------------------------------

/// Enable or disable stderr diagnostics at runtime.
///
/// Exposed so Unity can offer a menu item: `Tools / OpenXR (Linux) / Debug
/// Logging`. Equivalent to `UNITY_OPENXR_SHIM_DEBUG=1`, but without restarting
/// the editor, and it survives until the next call.
#[no_mangle]
pub extern "C" fn unity_openxr_SetDebug(enabled: bool) {
    crate::loader::set_debug(enabled);
    crate::shim_debug!(
        "debug logging {} from Unity",
        if enabled { "enabled" } else { "disabled" }
    );
}

/// Whether diagnostics are currently on.
#[no_mangle]
pub extern "C" fn unity_openxr_GetDebug() -> bool {
    crate::loader::debug_enabled()
}

#[cfg(test)]
mod panic_barrier_tests {
    use super::guarded;

    #[test]
    fn returns_value_when_no_panic() {
        assert_eq!(guarded(0, || 42), 42);
    }

    #[test]
    fn returns_default_on_panic() {
        assert_eq!(guarded(-1, || panic!("boom")), -1);
    }

    #[test]
    fn defaults_survive_arbitrary_panics() {
        assert!(!guarded(false, || -> bool { panic!("string panic") }));
        assert!(guarded(true, || -> bool { std::panic::panic_any(7) }));
    }
}
