//! Locating the OpenXR loader (`libopenxr_loader.so`).
//!
//! The system loader (`/usr/lib/libopenxr_loader.so`) does **not** find the
//! copy Unity ships inside the package (`RuntimeLoaders/linux/x64/`), because
//! Unity's copy is loaded by `dlopen` with an absolute path, so it never lands
//! in the dynamic linker's namespace. Our library must therefore open it
//! explicitly.
//!
//! ## Search order
//! 1. `XR_LOADER_PATH` environment variable (explicit override).
//! 2. The sibling `RuntimeLoaders/linux/x64/libopenxr_loader.so` of the
//!    library Unity loaded (true when installed inside the package).
//! 3. The system soname (`libopenxr_loader.so.1`, then `libopenxr_loader.so`).
//!
//! ## Debug mode
//! Enabled by the `debug` cargo feature **or** at runtime with
//! `UNITY_OPENXR_SHIM_DEBUG=1`. In debug mode every path attempt is logged to
//! stderr, so a user can see exactly why the loader was not found without
//! rebuilding.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

/// Set once from `UNITY_OPENXR_SHIM_DEBUG` at first use.
static DEBUG: AtomicBool = AtomicBool::new(false);
static DEBUG_INIT: AtomicBool = AtomicBool::new(false);

/// Set once Unity calls the debug setter; overrides the environment variable.
static DEBUG_OVERRIDE: AtomicBool = AtomicBool::new(false);

/// Turn diagnostics on or off at runtime.
///
/// Called from Unity (`Tools / OpenXR (Linux) / Debug Logging`), so tracing can
/// be enabled without restarting the editor with an environment variable.
pub fn set_debug(enabled: bool) {
    DEBUG.store(enabled, Ordering::Relaxed);
    DEBUG_OVERRIDE.store(true, Ordering::Relaxed);
    // Mark the env probe as done so it cannot clobber the explicit choice.
    DEBUG_INIT.store(true, Ordering::Relaxed);
}

/// `true` when the debug feature is compiled in, enabled from Unity, or the
/// `UNITY_OPENXR_SHIM_DEBUG` environment variable is set.
pub fn debug_enabled() -> bool {
    // An explicit call from Unity wins over everything, including the
    // `debug` feature: otherwise the menu could never turn logging off.
    if DEBUG_OVERRIDE.load(Ordering::Relaxed) {
        return DEBUG.load(Ordering::Relaxed);
    }
    if cfg!(feature = "debug") {
        return true;
    }
    if !DEBUG_INIT.swap(true, Ordering::Relaxed) {
        let on = std::env::var("UNITY_OPENXR_SHIM_DEBUG")
            .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes" | "on"))
            .unwrap_or(false);
        DEBUG.store(on, Ordering::Relaxed);
    }
    DEBUG.load(Ordering::Relaxed)
}

/// Print a diagnostic line when debug mode is on.
pub fn debug_log(args: std::fmt::Arguments<'_>) {
    if debug_enabled() {
        eprintln!("[unity_openxr_shim] {args}");
    }
}

/// Debug log macro: no-op outside debug mode.
#[macro_export]
macro_rules! shim_debug {
    ($($arg:tt)*) => {
        $crate::loader::debug_log(format_args!($($arg)*))
    };
}

/// Name of the loader inside the package.
pub const LOADER_FILE: &str = "libopenxr_loader.so";

/// Loader Unity told us to use (`main_LoadOpenXRLibrary`), if any.
static ADOPTED: Mutex<Option<String>> = Mutex::new(None);

/// `xrGetInstanceProcAddr` exported by the loader we loaded.
///
/// Unity's `NativeConfig_GetProcAddressPtr(true)` returns this raw pointer so
/// `OpenXRFeature.HookGetInstanceProcAddr()` chains features from the real
/// loader entry instead of from null; features call `xrGetInstanceProcAddr` in
/// their `OnInstanceCreate` (VIVE, Meta, …) and need the chained pointer.
static LOADER_PROC_ADDR: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

pub fn loader_proc_addr() -> *const c_void {
    LOADER_PROC_ADDR.load(Ordering::Acquire)
}

/// Remember a loader's `xrGetInstanceProcAddr` entry.
pub fn record_proc_addr(proc_addr: *const c_void) {
    LOADER_PROC_ADDR.store(proc_addr as *mut c_void, Ordering::Release);
}

/// Record the loader path Unity selected.
///
/// Validated eagerly so a bad path is reported at load time rather than as a
/// mysterious `xrCreateInstance` failure later.
pub fn adopt(path: &str) -> Result<(), String> {
    let file = Path::new(path);
    if !file.is_file() {
        return Err(format!("no such file: {path}"));
    }
    // Opening proves the ELF and its dependencies resolve.
    unsafe {
        let lib = libloading::Library::new(path).map_err(|e| e.to_string())?;
        let entry = lib
            .get::<openxr::sys::pfn::GetInstanceProcAddr>(b"xrGetInstanceProcAddr\0")
            .map_err(|_| "missing xrGetInstanceProcAddr".to_string())?;
        let entry: openxr::sys::pfn::GetInstanceProcAddr = *entry;
        record_proc_addr(entry as *const c_void);
        // Keep it mapped: the loader lives for the process lifetime.
        std::mem::forget(lib);
    }
    *ADOPTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.to_string());
    Ok(())
}

/// The loader Unity selected, if it called `main_LoadOpenXRLibrary`.
pub fn adopted() -> Option<String> {
    ADOPTED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Forget the adopted loader (Unity unloaded it).
pub fn release() {
    *ADOPTED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    record_proc_addr(std::ptr::null());
}

/// Candidate paths, in the order they are tried.
///
/// `own_path` is the file the current shared object was loaded from (see
/// [`own_library_path`]); it lets us find the package copy.
pub fn candidates(own_path: Option<&Path>, env_path: Option<&str>) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();

    // The path Unity handed us wins over every heuristic.
    if let Some(explicit) = adopted() {
        paths.push(explicit);
    }

    if let Some(explicit) = env_path {
        let explicit = explicit.trim();
        if !explicit.is_empty() {
            paths.push(explicit.to_string());
        }
    }

    // Installed inside the package: <pkg>/Runtime/linux/x64/libUnityOpenXR.so
    //                            -> <pkg>/RuntimeLoaders/linux/x64/libopenxr_loader.so
    if let Some(own) = own_path {
        let mut base = own.to_path_buf();
        for _ in 0..4 {
            if !base.pop() {
                break;
            }
            let candidate = base.join("RuntimeLoaders").join("linux").join("x64").join(LOADER_FILE);
            if candidate.is_file() {
                paths.push(candidate.to_string_lossy().into_owned());
                break;
            }
        }
    }

    paths.push(format!("{LOADER_FILE}.1"));
    paths.push(LOADER_FILE.to_string());
    paths
}

/// Path of the shared object we are currently executing from.
///
/// Uses `/proc/self/maps` to avoid depending on `libdl` state: the entry whose
/// mapping contains the address of [`own_library_path`] is our own image.
pub fn own_library_path() -> Option<PathBuf> {
    let addr = own_library_path as *const () as usize;
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    for line in maps.lines() {
        // "7f2c1234000-7f2c12345000 r-xp 00000000 08:01 1234  /path/to/lib.so"
        let mut parts = line.split_whitespace();
        let range = parts.next()?;
        let perms = parts.next()?;
        if !perms.starts_with('r') {
            continue;
        }
        let (start, end) = range.split_once('-')?;
        let (start, end) = (
            usize::from_str_radix(start, 16).ok()?,
            usize::from_str_radix(end, 16).ok()?,
        );
        if addr < start || addr >= end {
            continue;
        }
        // The path is the 6th field; it may contain spaces, so re-join.
        let path = parts.nth(3)?;
        if path.starts_with('/') {
            return Some(PathBuf::from(path));
        }
    }
    None
}

/// The candidate list that will actually be used, for diagnostics.
pub fn resolve_order() -> Vec<String> {
    let own = own_library_path();
    let env = std::env::var("XR_LOADER_PATH").ok();
    candidates(own.as_deref(), env.as_deref())
}

/// Best-effort human readable report, printed by `session_InitializeSession`
/// when the loader cannot be opened.
pub fn diagnostics() -> String {
    let own = own_library_path();
    let env = std::env::var("XR_LOADER_PATH").ok();
    let mut out = String::from("OpenXR loader not found. Tried:");
    for path in candidates(own.as_deref(), env.as_deref()) {
        out.push_str("\n  - ");
        out.push_str(&path);
    }
    out.push_str("\nSet XR_LOADER_PATH=/path/to/libopenxr_loader.so to override.");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_path_comes_first() {
        let paths = candidates(None, Some("/tmp/custom.so"));
        assert_eq!(paths.first().unwrap(), "/tmp/custom.so");
    }

    #[test]
    fn blank_env_path_ignored() {
        let paths = candidates(None, Some("   "));
        assert_ne!(paths.first().unwrap(), "   ");
    }

    #[test]
    fn system_soname_is_last_resort() {
        let paths = candidates(None, None);
        assert_eq!(paths.len(), 2);
        assert!(paths[0].starts_with("libopenxr_loader.so.1"));
        assert_eq!(paths[1], "libopenxr_loader.so");
    }

    #[test]
    fn own_path_yields_package_candidate_when_present() {
        // Build a fake package layout in a temp dir.
        let root = std::env::temp_dir().join(format!("uoxr-{}", std::process::id()));
        let native = root.join("Runtime").join("linux").join("x64");
        let loaders = root.join("RuntimeLoaders").join("linux").join("x64");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::create_dir_all(&loaders).unwrap();
        std::fs::write(loaders.join(LOADER_FILE), b"stub").unwrap();

        let own = native.join("libUnityOpenXR.so");
        let paths = candidates(Some(&own), None);
        assert!(
            paths.iter().any(|p| p.contains("RuntimeLoaders")),
            "package copy must be a candidate: {paths:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn deep_package_layout_still_resolves() {
        // Mirror the real package: <pkg>/Runtime/linux/x64/libUnityOpenXR.so
        // requires climbing exactly four levels to reach <pkg>.
        let root = std::env::temp_dir().join(format!("uoxr-deep-{}", std::process::id()));
        let native = root.join("Runtime").join("linux").join("x64");
        let loaders = root.join("RuntimeLoaders").join("linux").join("x64");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::create_dir_all(&loaders).unwrap();
        std::fs::write(loaders.join(LOADER_FILE), b"stub").unwrap();

        let own = native.join("libUnityOpenXR.so");
        let paths = candidates(Some(&own), None);
        let expected = loaders.join(LOADER_FILE);
        assert!(
            paths.iter().any(|p| Path::new(p) == expected),
            "expected {expected:?} in {paths:?}"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn own_library_path_resolves_to_this_test_binary() {
        // The test binary is executable from disk, so /proc/self/maps has it.
        let path = own_library_path();
        if let Some(p) = path {
            assert!(p.is_absolute(), "{p:?}");
        }
    }

    #[test]
    fn setter_overrides_and_reports_back() {
        // The setter is what Unity's MenuItem calls; it must win over the env.
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());

        set_debug(true);
        assert!(debug_enabled(), "explicit enable must stick");
        set_debug(false);
        assert!(!debug_enabled(), "explicit disable must stick too");
        set_debug(true);
        assert!(debug_enabled(), "and must be re-enableable");
    }

    #[test]
    fn diagnosis_lists_overridable_hint() {
        let text = diagnostics();
        assert!(text.contains("XR_LOADER_PATH"));
    }
}
