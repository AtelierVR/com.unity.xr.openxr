//! Shared state and types for the Linux x64 Unity OpenXR shim.
//!
//! Everything here is deliberately `unsafe`-heavy and mirrors the C ABI of
//! Unity's `libUnityOpenXR.so`. Do not add abstraction that changes layout.

use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr;
use std::sync::Mutex;

use openxr as xr;

// ---------------------------------------------------------------------------
// Contract with Unity (see Runtime/Features/OpenXRFeature.cs `NativeEvent`)
// ---------------------------------------------------------------------------

/// Ordinals are load-bearing: Unity casts the value straight to its enum.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeEvent {
    XrSetupConfigValues = 0,
    XrSystemIdChanged = 1,
    XrInstanceChanged = 2,
    XrSessionChanged = 3,
    XrBeginSession = 4,
    XrSessionStateChanged = 5,
    XrChangedSpaceApp = 6,
    XrEndSession = 7,
    XrDestroySession = 8,
    XrDestroyInstance = 9,
    XrIdle = 10,
    XrReady = 11,
    XrSynchronized = 12,
    XrVisible = 13,
    XrFocused = 14,
    XrStopping = 15,
    XrExiting = 16,
    XrLossPending = 17,
    XrInstanceLossPending = 18,
    XrRestartRequested = 19,
    XrRequestRestartLoop = 20,
    XrRequestGetSystemLoop = 21,
    XrExtensionsReady = 22,
}

/// C#: `delegate void ReceiveNativeEventDelegate(NativeEvent e, ulong payload)`
pub type ReceiveNativeEvent = extern "C" fn(event: i32, payload: u64);

/// C#: `delegate void XrPollEventCallback(XrEventDataBaseHeader* eventData)`
pub type PollEventCallback = extern "C" fn(event: *mut c_void);

// ---------------------------------------------------------------------------
// Global state
// ---------------------------------------------------------------------------

pub struct ShimState {
    // Set by C# before stage 1.
    pub receive_native_event: Option<ReceiveNativeEvent>,
    pub poll_event_cb: Option<PollEventCallback>,

    // Application info (used for XrInstanceCreateInfo).
    pub app_name: String,
    pub app_version: String,
    pub engine_version: String,

    // Requested API version (default 1.0.0).
    pub api_version: (u32, u32, u32),

    // Extension strings requested through `unity_ext_RequestEnableExtensionString`
    // and the currently advertised/available extension list.
    pub requested_extensions: Vec<String>,
    pub available_extensions: Vec<String>,

    // Session config.
    pub form_factor: i32,
    pub view_configuration_type: i32,
    pub environment_blend_mode: i32,

    // OpenXR objects.
    pub instance: Option<xr::Instance>,
    pub system_id: Option<xr::SystemId>,
    pub session: Option<xr::Session<xr::Vulkan>>,

    // Reported values.
    pub session_state: (i32, i32), // (old, new)
    pub is_session_focused: bool,
    pub runtime_name: String,
    pub runtime_version: u64,
    pub plugin_version: String,
    pub last_error: Option<CString>,

    // Unity's own xrGetInstanceProcAddr (set by C#), kept so features can chain.
    pub unity_proc_addr: Option<*const c_void>,
}

// The pointers we store are only ever dereferenced on Unity's thread.
unsafe impl Send for ShimState {}
unsafe impl Sync for ShimState {}

impl Default for ShimState {
    fn default() -> Self {
        Self {
            receive_native_event: None,
            poll_event_cb: None,
            app_name: "Unity".into(),
            app_version: "0.0.0".into(),
            engine_version: "Unity".into(),
            api_version: (1, 0, 0),
            requested_extensions: Vec::new(),
            available_extensions: Vec::new(),
            form_factor: xr::FormFactor::HEAD_MOUNTED_DISPLAY.into_raw(),
            view_configuration_type: xr::ViewConfigurationType::PRIMARY_STEREO.into_raw(),
            environment_blend_mode: xr::EnvironmentBlendMode::OPAQUE.into_raw(),
            instance: None,
            system_id: None,
            session: None,
            session_state: (0, 0),
            is_session_focused: false,
            runtime_name: String::new(),
            runtime_version: 0,
            plugin_version: env!("CARGO_PKG_VERSION").into(),
            last_error: None,
            unity_proc_addr: None,
        }
    }
}

pub static STATE: Mutex<ShimState> = Mutex::new(ShimState {
    receive_native_event: None,
    poll_event_cb: None,
    app_name: String::new(),
    app_version: String::new(),
    engine_version: String::new(),
    api_version: (1, 0, 0),
    requested_extensions: Vec::new(),
    available_extensions: Vec::new(),
    form_factor: 1,
    view_configuration_type: 2,
    environment_blend_mode: 1,
    instance: None,
    system_id: None,
    session: None,
    session_state: (0, 0),
    is_session_focused: false,
    runtime_name: String::new(),
    runtime_version: 0,
    plugin_version: String::new(),
    last_error: None,
    unity_proc_addr: None,
});

/// Lock the global state, recovering from a poisoned mutex (a panic in one
/// entry point must never wedge the XR thread).
pub fn state() -> std::sync::MutexGuard<'static, ShimState> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub fn notify(event: NativeEvent, payload: u64) {
    // Copy the callback out and drop the `STATE` guard *before* calling it:
    // Unity's `ReceiveNativeEvent` re-enters the shim synchronously (for
    // example it calls `session_BeginSession`), which would deadlock on the
    // same non-reentrant mutex.
    let cb = { state().receive_native_event };
    if let Some(cb) = cb {
        cb(event as i32, payload);
    }
}

pub fn set_error<E: std::fmt::Display>(e: E) {
    let msg = CString::new(e.to_string()).unwrap_or_else(|_| CString::new("error").unwrap());
    state().last_error = Some(msg);
}

/// Borrow a C string coming from Unity. Never stores it.
///
/// # Safety
/// `p` must be null or point to a NUL-terminated string that stays valid for
/// the returned lifetime.
pub unsafe fn cstr<'a>(p: *const c_char) -> Option<&'a str> {
    if p.is_null() {
        return None;
    }
    CStr::from_ptr(p).to_str().ok()
}

pub fn null_ptr() -> *const c_void {
    ptr::null()
}

// Vulkan graphics binding. Stage 1 intentionally stays inert: hooking Vulkan
// session creation is the last piece and must not run before Unity's graphics
// device exists.
pub fn log_unimplemented(name: &str) {
    log::debug!("[openxr-shim] {name} not implemented yet");
}

// --- Logging --------------------------------------------------------------

/// `HH:MM:SS.mmm` for the current UTC time.
///
/// Without a timestamp a log can prove *what* happened but never *how often*:
/// a stutter every second and a stutter once at startup read identically. This
/// is written with plain integer arithmetic because the crate has no time
/// dependency (`libc::localtime_r` would need an extra unsafe dance for no
/// gain — deltas are all we need).
fn clock_stamp() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let secs = (ms / 1000) % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60,
        ms % 1000
    )
}

/// Bridges the `log` crate to stderr.
///
/// Unity captures stderr into its console, and **without a registered logger
/// every `log::warn!`/`log::error!` in this crate is silently discarded** —
/// which is why earlier diagnostics appeared to say nothing at all.
struct ShimLogger;

impl log::Log for ShimLogger {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let line = format!(
                "[{}] [unity_openxr_shim] {}: {}\n",
                clock_stamp(),
                record.level(),
                record.args()
            );
            eprint!("{line}");

            // Unity buffers its console output, so when the graphics thread
            // stalls the last lines never reach Editor.log. Mirror Info and
            // above to an unbuffered file so a hang can be pinpointed.
            if record.level() <= log::Level::Info {
                use std::io::Write;
                let path = std::env::var("UNITY_OPENXR_SHIM_LOG")
                    .unwrap_or_else(|_| "/tmp/unity_openxr_shim.log".to_string());
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                {
                    let _ = f.write_all(line.as_bytes());
                }
            }
        }
    }

    fn flush(&self) {}
}

static LOGGER: ShimLogger = ShimLogger;

/// Idempotently install [`ShimLogger`]. Cheap after the first call.
pub fn init_logging() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = log::set_logger(&LOGGER);
        // Lifecycle lines (interface lookups, provider registration) must always
        // be visible: they are few, and hiding them behind an opt-in switch cost
        // a full debugging session. Only `debug`/`trace` stay gated by the Unity
        // menu and the `UNITY_OPENXR_SHIM_DEBUG` env var.
        let level = if crate::loader::debug_enabled() {
            log::LevelFilter::Debug
        } else {
            log::LevelFilter::Info
        };
        log::set_max_level(level);
    });
}
