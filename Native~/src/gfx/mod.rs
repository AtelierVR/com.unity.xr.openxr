//! Graphics backend dispatch, modelled on `Packages/nox.panels/Native~/src/gfx`.
//!
//! Unity tells a native plugin which API is rendering through
//! `IUnityGraphics::GetRenderer()` at `UnityPluginLoad`. Every backend-specific
//! action (Unity device lookup, OpenXR graphics binding, eye-texture copy) is
//! selected from that value so a code path can never poke another API's Unity
//! interface: asking for `IUnityGraphicsVulkan` while the editor renders with
//! OpenGL walks Unity's uninitialised Vulkan state.
//!
//! Today only the Vulkan path presents. The other renderers are detected and
//! reported with an actionable message instead of being silently driven through
//! the Vulkan path; the per-backend binding/copy (OpenGL, D3D11, D3D12) plugs in
//! here the same way `nox.panels` swaps `vulkan.rs` for `d3d11.rs`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, Ordering};

static CURRENT_RENDERER: AtomicI32 = AtomicI32::new(-1);

/// Record the renderer Unity reported at `UnityPluginLoad`.
pub fn set_current(renderer: i32) {
    CURRENT_RENDERER.store(renderer, Ordering::Release);
}

/// Renderer Unity reported at `UnityPluginLoad`, or `-1` before it ran.
pub fn current() -> i32 {
    CURRENT_RENDERER.load(Ordering::Acquire)
}

/// `kUnityGfxRenderer` values from `IUnityGraphics.h`.
pub const RENDERER_DIRECT3D9: i32 = 1;
pub const RENDERER_DIRECT3D11: i32 = 2;
pub const RENDERER_NULL: i32 = 4;
pub const RENDERER_OPENGLES2: i32 = 8;
pub const RENDERER_OPENGLES3: i32 = 11;
pub const RENDERER_METAL: i32 = 16;
pub const RENDERER_OPENGL_CORE: i32 = 17;
pub const RENDERER_DIRECT3D12: i32 = 18;
pub const RENDERER_VULKAN: i32 = 21;

/// Backend that can actually create an OpenXR session and present a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Vulkan,
    OpenGl,
    Direct3D11,
    Direct3D12,
    Metal,
    None,
}

impl Backend {
    pub fn name(self) -> &'static str {
        match self {
            Backend::Vulkan => "vulkan",
            Backend::OpenGl => "opengl",
            Backend::Direct3D11 => "d3d11",
            Backend::Direct3D12 => "d3d12",
            Backend::Metal => "metal",
            Backend::None => "none",
        }
    }

    /// True when this backend has a working OpenXR graphics binding + copy.
    pub fn presents(self) -> bool {
        matches!(self, Backend::Vulkan)
    }
}

/// Human-readable `kUnityGfxRenderer`.
pub fn renderer_name(renderer: i32) -> &'static str {
    match renderer {
        RENDERER_DIRECT3D9 => "d3d9",
        RENDERER_DIRECT3D11 => "d3d11",
        RENDERER_NULL => "null",
        RENDERER_OPENGLES2 => "gles2",
        RENDERER_OPENGLES3 => "gles3",
        RENDERER_METAL => "metal",
        RENDERER_OPENGL_CORE => "glcore",
        RENDERER_DIRECT3D12 => "d3d12",
        RENDERER_VULKAN => "vulkan",
        -1 => "unavailable",
        _ => "other",
    }
}

/// Map a Unity renderer to the OpenXR graphics backend it implies.
pub fn backend_for(renderer: i32) -> Backend {
    match renderer {
        RENDERER_VULKAN => Backend::Vulkan,
        RENDERER_OPENGL_CORE => Backend::OpenGl,
        RENDERER_DIRECT3D11 => Backend::Direct3D11,
        RENDERER_DIRECT3D12 => Backend::Direct3D12,
        RENDERER_METAL => Backend::Metal,
        _ => Backend::None,
    }
}

/// Detect the active renderer from the `IUnityInterfaces*` Unity hands to
/// `UnityPluginLoad`.
///
/// # Safety
/// `unity_interfaces` must be the pointer Unity passes to `UnityPluginLoad`.
pub unsafe fn detect(unity_interfaces: *mut c_void) -> i32 {
    unsafe { crate::unity_vulkan::current_renderer(unity_interfaces) }
}

/// Renderer the plugin was loaded with.
pub fn current_backend() -> Backend {
    backend_for(current())
}

/// Why the current renderer cannot present through OpenXR yet, or `None` when
/// its backend is wired. Mirrors the message style of `nox.panels` so the
/// operator gets one actionable line in the log and in Project Validation.
pub fn unsupported_reason(renderer: i32) -> Option<String> {
    let backend = backend_for(renderer);
    if backend.presents() {
        return None;
    }
    Some(match backend {
        Backend::OpenGl => format!(
            "Unity renders with OpenGL ({}) but the OpenXR shim only presents through Vulkan: \
             start the editor with -force-vulkan",
            renderer_name(renderer)
        ),
        Backend::Direct3D11 | Backend::Direct3D12 | Backend::Metal => format!(
            "Unity renders with {} but this shim build only presents through Vulkan; \
             the {} backend is selected by gfx::backend_for() and not implemented yet",
            renderer_name(renderer),
            backend.name()
        ),
        Backend::None | Backend::Vulkan => format!(
            "Unity graphics API '{}' (kUnityGfxRenderer={renderer}) is not supported \
             (Vulkan, OpenGL, Direct3D11 and Direct3D12 are the known backends)",
            renderer_name(renderer)
        ),
    })
}
