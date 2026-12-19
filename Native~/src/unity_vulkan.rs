//! Unity ⇄ Vulkan interop.
//!
//! Unity owns the `VkInstance`/`VkPhysicalDevice`/`VkDevice`. An OpenXR session on
//! Linux x64 **cannot** be created without a `XrGraphicsBindingVulkanKHR` built
//! from them, so the shim has to ask Unity for its Vulkan objects.
//!
//! The contract is Unity's standard native-plugin API (stable for years):
//!
//! ```c
//! void UnityPluginLoad(IUnityInterfaces* unityInterfaces);
//! void UnityPluginUnload();
//! ```
//!
//! `IUnityInterfaces::GetInterface(guid)` then yields `IUnityGraphicsVulkanV2`,
//! whose `Instance()` returns Unity's `UnityVulkanInstance`.
//!
//! Everything below mirrors `IUnityGraphicsVulkan.h` byte-for-byte; the structs
//! are `#[repr(C)]` and the vtables are plain function-pointer arrays.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

// --- Unity interface GUIDs (from UNITY_REGISTER_INTERFACE_GUID) ------------

/// `IUnityGraphicsVulkanV2`: {0x329334C09DCA4787, 0xB347DD92A0097FFC}
pub const GUID_VULKAN_V2: UnityInterfaceGuid = UnityInterfaceGuid {
    high: 0x3293_34C0_9DCA_4787,
    low: 0xB347_DD92_A009_7FFC,
};

/// `IUnityGraphicsVulkan`: {0x95355348d4ef4e11, 0x9789313dfcffcc87}
pub const GUID_VULKAN_V1: UnityInterfaceGuid = UnityInterfaceGuid {
    high: 0x9535_5348_d4ef_4e11,
    low: 0x9789_313d_fcff_cc87,
};

/// `IUnityGraphics`: {0x7cba0a9ca4ddb544, 0x8c5ad4926eb17b11}, from
/// `GetUnityInterfaceGUID<IUnityGraphics>()` in `libXRSDKOpenVR.so` (0x34afe).
pub const GUID_GRAPHICS: UnityInterfaceGuid = UnityInterfaceGuid {
    high: 0x7cba_0a9c_a4dd_b544,
    low: 0x8c5a_d492_6eb1_7b11,
};

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnityInterfaceGuid {
    pub high: u64,
    pub low: u64,
}

/// Unity's Vulkan objects, exactly as `IUnityGraphicsVulkan.h` lays them out.
///
/// Only the fields the shim needs are meaningful; `reserved` keeps the size
/// and offsets intact across Unity versions.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct UnityVulkanInstance {
    pub pipeline_cache: *mut c_void,
    pub instance: *mut c_void,
    pub physical_device: *mut c_void,
    pub device: *mut c_void,
    pub graphics_queue: *mut c_void,
    pub get_instance_proc_addr: Option<unsafe extern "C" fn(*mut c_void, *const i8) -> *mut c_void>,
    pub queue_family_index: u32,
    pub reserved: [*mut c_void; 8],
}

impl Default for UnityVulkanInstance {
    fn default() -> Self {
        UnityVulkanInstance {
            pipeline_cache: std::ptr::null_mut(),
            instance: std::ptr::null_mut(),
            physical_device: std::ptr::null_mut(),
            device: std::ptr::null_mut(),
            graphics_queue: std::ptr::null_mut(),
            get_instance_proc_addr: None,
            queue_family_index: 0,
            reserved: [std::ptr::null_mut(); 8],
        }
    }
}

impl UnityVulkanInstance {
    /// True when Unity actually gave us a usable device.
    pub fn is_complete(&self) -> bool {
        !self.instance.is_null()
            && !self.physical_device.is_null()
            && !self.device.is_null()
            && !self.graphics_queue.is_null()
    }
}

// --- Vtables ---------------------------------------------------------------
//
// Only the leading slots are declared. C vtables are prefix-compatible, so
// reading slot N is correct even when the real struct has more members — and
// we never call anything past the slots we declare.

/// `IUnityInterfaces::{GetInterface, RegisterInterface, ...}`
///
/// Slot 0 is untyped on purpose: Unity 6 passes the GUID **by reference and
/// without `this`** (see [`fetch_interface`]).
#[repr(C)]
pub struct UnityInterfacesVtable {
    pub get_interface: Option<unsafe extern "C" fn() -> *mut c_void>,
    pub register_interface: Option<unsafe extern "C" fn() -> *mut c_void>,
}

/// `IUnityGraphics::GetRenderer()` — slot 0 of the documented interface.
#[repr(C)]
pub struct UnityGraphicsVtable {
    pub get_renderer: Option<unsafe extern "C" fn(this: *mut c_void) -> i32>,
}

/// Unity 6 convention: `void* GetInterface(const UnityInterfaceGUID&)`.
type GetInterfaceByRef = unsafe extern "C" fn(guid: *const UnityInterfaceGuid) -> *mut c_void;

/// Legacy convention: `void* IUnityInterfaces::GetInterface(UnityInterfaceGUID)`.
type GetInterfaceByValue =
    unsafe extern "C" fn(this: *mut c_void, guid: UnityInterfaceGuid) -> *mut c_void;

/// Ask Unity for an interface, tolerating both calling conventions.
///
/// The by-reference form is tried first because it is what Unity 6 uses; the
/// by-value form is kept for older players. Neither call can touch invalid
/// memory: the worst case is a GUID that matches nothing.
///
/// # Safety
/// `unity_interfaces` must be the pointer Unity hands to `UnityPluginLoad`.
pub unsafe fn fetch_interface(
    unity_interfaces: *mut c_void,
    guid: &UnityInterfaceGuid,
) -> *mut c_void {
    if unity_interfaces.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: Unity owns this object for the lifetime of the process.
    let vt = unsafe { &*(unity_interfaces as *const UnityInterfacesVtable) };
    let Some(slot) = vt.get_interface else {
        return std::ptr::null_mut();
    };
    // SAFETY: slot 0 is `GetInterface` in every known layout.
    let by_ref: GetInterfaceByRef = unsafe { std::mem::transmute(slot) };
    let found = unsafe { by_ref(guid) };
    if !found.is_null() {
        return found;
    }
    // SAFETY: same slot, legacy ABI; `unity_interfaces` is a live pointer.
    let by_value: GetInterfaceByValue = unsafe { std::mem::transmute(slot) };
    unsafe { by_value(unity_interfaces, *guid) }
}

/// Ask Unity which graphics API is actually rendering.
///
/// Returns `-1` when `IUnityGraphics` is not served, which is what happens when
/// the plugin is loaded outside a graphics context.
///
/// # Safety
/// `unity_interfaces` must be the pointer Unity hands to `UnityPluginLoad`.
pub unsafe fn current_renderer(unity_interfaces: *mut c_void) -> i32 {
    let iface = unsafe { fetch_interface(unity_interfaces, &GUID_GRAPHICS) };
    if iface.is_null() {
        return -1;
    }
    // SAFETY: slot 0 of IUnityGraphics is `GetRenderer` in every version.
    let vt = unsafe { &*(iface as *const UnityGraphicsVtable) };
    match vt.get_renderer {
        Some(f) => unsafe { f(iface) },
        None => -1,
    }
}

/// `IUnityGraphicsVulkan` / `IUnityGraphicsVulkanV2`, slot for slot.
///
/// Per Unity's own `IUnityGraphicsVulkan.h`, **both** versions put `Instance()`
/// in slot 3: v1 is `InterceptInitialization`, `InterceptVulkanAPI`,
/// `ConfigureEvent`, `Instance`, … and v2 only inserts `AddInterceptInitialization`
/// / `RemoveInterceptInitialization` *after* `Instance`. Calling slot 0 returned
/// garbage (`ready=false`) — or crashed — instead of the device.
#[repr(C)]
pub struct UnityGraphicsVulkanVtable {
    pub intercept_initialization: Option<unsafe extern "C" fn()>,
    pub intercept_vulkan_api: Option<unsafe extern "C" fn()>,
    pub configure_event: Option<unsafe extern "C" fn()>,
    pub instance: Option<unsafe extern "C" fn(this: *mut c_void) -> UnityVulkanInstance>,
}

static VULKAN_READY: AtomicBool = AtomicBool::new(false);

/// The `IUnityInterfaces*` Unity handed us, kept so interfaces can be queried
/// later — provider registration is retried from managed code once XR starts.
static UNITY_INTERFACES: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Remember `IUnityInterfaces` for later lookups.
pub fn set_unity_interfaces(interfaces: *mut c_void) {
    UNITY_INTERFACES.store(interfaces, Ordering::Release);
}

/// The last `IUnityInterfaces*` Unity gave us, or null.
pub fn unity_interfaces() -> *mut c_void {
    UNITY_INTERFACES.load(Ordering::Acquire)
}
static mut VULKAN_INTERFACE: *mut c_void = std::ptr::null_mut();

/// Resolve Unity's Vulkan instance through `IUnityInterfaces`.
///
/// # Safety
/// `unity_interfaces` must be the pointer Unity hands to `UnityPluginLoad`.
unsafe fn fetch_vulkan_interface(unity_interfaces: *mut c_void) -> Option<*mut c_void> {
    if unity_interfaces.is_null() {
        return None;
    }
    // V1 first: its layout is documented (`Instance()` is slot 0). The v2 GUID
    // is only used as a handle, never queried through a guessed slot.
    let v1 = unsafe { fetch_interface(unity_interfaces, &GUID_VULKAN_V1) };
    if !v1.is_null() {
        return Some(v1);
    }
    let v2 = unsafe { fetch_interface(unity_interfaces, &GUID_VULKAN_V2) };
    if v2.is_null() {
        None
    } else {
        Some(v2)
    }
}

/// Read Unity's Vulkan device by calling the interface's `Instance()` slot.
///
/// # Safety
/// `interface` must come from [`fetch_vulkan_interface`].
unsafe fn read_unity_vulkan_instance(interface: *mut c_void) -> Option<UnityVulkanInstance> {
    if interface.is_null() {
        return None;
    }

    // SAFETY: v1 and v2 both expose `Instance()` as the 4th virtual, so the
    // same layout is valid for whichever GUID Unity handed us.
    let vt = &*(interface as *const UnityGraphicsVulkanVtable);
    vt.instance.map(|f| f(interface))
}

/// Unity's `UnityPluginLoad` entry point.
///
/// Unity calls this from its loader, on the thread that owns the graphics
/// device, *before* the XR loader starts. This is where we grab the Vulkan
/// objects.
///
/// # Safety
/// Called by Unity; `unity_interfaces` must be a valid `IUnityInterfaces*`.
#[no_mangle]
pub unsafe extern "C" fn UnityPluginLoad(unity_interfaces: *mut c_void) {
    // First call Unity makes into the plugin: install the logger before
    // anything else so no diagnostic is lost.
    crate::state::init_logging();
    crate::crashlog::install();
    set_unity_interfaces(unity_interfaces);

    VULKAN_READY.store(false, Ordering::Release);
    unsafe {
        VULKAN_INTERFACE = std::ptr::null_mut();
    }

    // SAFETY: `unity_interfaces` comes from Unity.
    let renderer = unsafe { crate::gfx::detect(unity_interfaces) };
    crate::gfx::set_current(renderer);
    let backend = crate::gfx::backend_for(renderer);
    log::info!(
        "[openxr-shim] UnityPluginLoad: renderer={} (kUnityGfxRenderer={}) backend={}",
        crate::gfx::renderer_name(renderer),
        renderer,
        backend.name()
    );

    // `IUnityGraphicsVulkan` only exists on a Vulkan GfxDevice. Asking for it on
    // another renderer makes Unity walk uninitialised Vulkan state, which is how
    // we crashed inside `vk::InstanceImpl()`.
    if renderer != crate::gfx::RENDERER_VULKAN {
        match crate::gfx::unsupported_reason(renderer) {
            Some(reason) => log::warn!("[openxr-shim] UnityPluginLoad: {reason}"),
            None => log::warn!(
                "[openxr-shim] UnityPluginLoad: skipping IUnityGraphicsVulkan, renderer is {}",
                crate::gfx::renderer_name(renderer)
            ),
        }
        if fetch_vulkan_interface(unity_interfaces).is_some() {
            log::warn!("[openxr-shim] UnityPluginLoad: Vulkan interface present but unused");
        }
    } else {
        match fetch_vulkan_interface(unity_interfaces) {
            Some(iface) => {
                VULKAN_INTERFACE = iface;
                let ok = read_unity_vulkan_instance(iface)
                    .map(|v| v.is_complete())
                    .unwrap_or(false);
                VULKAN_READY.store(ok, Ordering::Release);
                log::info!("[openxr-shim] UnityPluginLoad: Vulkan interface={iface:p} ready={ok}");
            }
            None => {
                VULKAN_READY.store(false, Ordering::Release);
                log::warn!("[openxr-shim] UnityPluginLoad: IUnityGraphicsVulkan unavailable");
            }
        }
    }

    // Unity refuses to bring up XRDisplaySubsystem unless a display provider is
    // registered here; without it the subsystem fails with `error: 1` and XR
    // Management silently falls through to the next loader (OpenVR).
    match unsafe { crate::xr_display::register(unity_interfaces) } {
        Ok(()) => log::info!("[openxr-shim] UnityPluginLoad: display provider registered"),
        Err(reason) => {
            log::error!("[openxr-shim] UnityPluginLoad: display provider NOT registered: {reason}")
        }
    }

    // XR Management also needs an *input* provider: without it XRInputSubsystem
    // fails with `error: 1` and the whole OpenXR loader is abandoned even though
    // the display came up.
    match unsafe { crate::xr_display::register_input(unity_interfaces) } {
        Ok(()) => log::info!("[openxr-shim] UnityPluginLoad: input provider registered"),
        Err(reason) => {
            log::error!("[openxr-shim] UnityPluginLoad: input provider NOT registered: {reason}")
        }
    }
}

/// Unity's `UnityPluginUnload`.
///
/// Unity destroys its `VkInstance`/`VkDevice` immediately after this call (on
/// domain reload, play-mode exit or a fresh plugin load), so every object we
/// own must be released here. Leaving the blit engine alive keeps a command
/// pool, a fence and a command buffer pointing at freed device memory: the next
/// frame that touches them faults inside the driver.
#[no_mangle]
pub extern "C" fn UnityPluginUnload() {
    VULKAN_READY.store(false, Ordering::Release);
    crate::vk_engine::shutdown();
    unsafe {
        VULKAN_INTERFACE = std::ptr::null_mut();
    }
}

/// Returns Unity's Vulkan objects if `UnityPluginLoad` already provided them.
pub fn unity_vulkan_instance() -> Option<UnityVulkanInstance> {
    if !VULKAN_READY.load(Ordering::Acquire) {
        return None;
    }
    unsafe {
        let iface = VULKAN_INTERFACE;
        let v = read_unity_vulkan_instance(iface)?;
        if v.is_complete() {
            Some(v)
        } else {
            None
        }
    }
}

/// Human-readable reason for a missing Vulkan binding, used in error messages.
pub fn unavailable_reason() -> &'static str {
    if VULKAN_READY.load(Ordering::Acquire) {
        "Unity reported its Vulkan interface but the device is incomplete"
    } else {
        "Unity has not called UnityPluginLoad with IUnityGraphicsVulkan yet"
    }
}

// ---------------------------------------------------------------------------
// AccessTexture — turn a Unity native texture into a VkImage
// ---------------------------------------------------------------------------

/// `UnityVulkanMemory` (header, 72 bytes). Opaque to us.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct UnityVulkanMemory {
    pub device_memory: *mut c_void,
    pub offset: u64,
    pub size: u64,
    pub mapped: *mut c_void,
    pub flags: u32,
    pub memory_type_index: u32,
    pub reserved: [*mut c_void; 4],
}

/// `UnityVulkanImage` (header, 160 bytes). Only the fields we consume are
/// named; the reserved tail keeps the size exact.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct UnityVulkanImage {
    pub memory: UnityVulkanMemory,
    pub image: *mut c_void,
    pub layout: i32,
    pub aspect: u32,
    pub usage: u32,
    pub format: i32,
    pub extent: [u32; 3],
    pub tiling: i32,
    pub ty: i32,
    pub samples: i32,
    pub layers: i32,
    pub mip_count: i32,
    pub reserved: [*mut c_void; 4],
}

impl Default for UnityVulkanImage {
    fn default() -> Self {
        // SAFETY: all-zero is a valid representation of the plain-old-data struct.
        unsafe { std::mem::zeroed() }
    }
}

type AccessTextureFn = unsafe extern "C" fn(
    native_texture: *mut c_void,
    sub_resource: *const c_void,
    layout: i32,
    pipeline_stage_flags: u32,
    access_flags: u32,
    access_mode: i32,
    out_image: *mut UnityVulkanImage,
) -> bool;

/// `IUnityGraphicsVulkan` vtable prefix up to `AccessTexture` (slot 5).
#[repr(C)]
struct VulkanVtableAccess {
    intercept_initialization: *mut c_void,
    intercept_vulkan_api: *mut c_void,
    configure_event: *mut c_void,
    instance: *mut c_void,
    command_recording_state: *mut c_void,
    access_texture: Option<AccessTextureFn>,
}

/// Vulkan constants mirrored from `vulkan_core.h`.
const VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL: i32 = 5;
const VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT: u32 = 0x80;
const VK_ACCESS_SHADER_READ_BIT: u32 = 0x20;
/// `kUnityVulkanResourceAccess_ObserveOnly`
const UNITY_VULKAN_OBSERVE_ONLY: i32 = 0;

/// Convert a Unity native texture pointer (`QueryTextureDesc`'s `color.nativePtr`)
/// into the underlying Vulkan image.
///
/// Matches what Valve's OpenVR plugin does on Linux: `ObserveOnly` so Unity does
/// not insert barriers into a command buffer we do not control, and the caller
/// (our blit) provides its own barrier.
///
/// # Safety
/// `native_texture` must be a live texture pointer Unity returned for the
/// current graphics device. Called on the graphics thread only.
pub unsafe fn access_texture(native_texture: *mut c_void) -> Option<UnityVulkanImage> {
    if native_texture.is_null() || !VULKAN_READY.load(Ordering::Acquire) {
        return None;
    }
    let iface = unsafe { VULKAN_INTERFACE };
    if iface.is_null() {
        return None;
    }
    // SAFETY: v1 and v2 both place AccessTexture at slot 5.
    let vt = unsafe { &*(iface as *const VulkanVtableAccess) };
    let access = vt.access_texture?;
    let mut out = UnityVulkanImage::default();
    let ok = unsafe {
        access(
            native_texture,
            std::ptr::null(), // UnityVulkanWholeImage
            VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
            VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT,
            VK_ACCESS_SHADER_READ_BIT,
            UNITY_VULKAN_OBSERVE_ONLY,
            &mut out,
        )
    };
    if ok && !out.image.is_null() {
        Some(out)
    } else {
        None
    }
}
