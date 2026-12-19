//! Minimal implicit Vulkan layer that enables `VK_KHR_timeline_semaphore` on
//! every `VkDevice` the application creates.
//!
//! Why this exists
//! ---------------
//! Unity creates its `VkDevice` itself and exposes no way for a plugin to add
//! device extensions (`IUnityGraphicsVulkan` has no such entry point). SteamVR's
//! OpenXR runtime (`vrclient.so`) however calls `vkWaitSemaphoresKHR`
//! unconditionally while compositing, using a pointer it resolved through
//! `vkGetInstanceProcAddr`. The Khronos loader hands out a trampoline for that
//! name, but because the extension is not enabled on the device the trampoline's
//! dispatch slot is NULL, so the first `jmp *%rax` lands on address 0 and the
//! process dies with SIGSEGV inside vrclient — exactly what happened on the
//! second frame, right after the session reached VISIBLE.
//!
//! This layer intercepts `vkCreateDevice`, appends `VK_KHR_timeline_semaphore`
//! to the enabled extension list and turns on
//! `VkPhysicalDeviceTimelineSemaphoreFeatures::timelineSemaphore`, then calls the
//! next layer/driver unchanged. Nothing else is touched.
//!
//! It is an *implicit* layer, active by default and opt-out with
//! `UNITY_OPENXR_SHIM_NO_VULKAN_LAYER=1`. The extension and feature are only
//! added when the physical device actually advertises timeline semaphore, so
//! enabling it globally cannot break a device that lacks it.
//!
//! Build/install: `./build.sh`.

#![allow(non_snake_case, non_camel_case_types)]

use std::ffi::{c_char, c_void, CStr};
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

type VkResult = i32;
type VkBool32 = u32;
type VkVoidFn = *const c_void;

type VkInstance = *mut c_void;
type VkDevice = *mut c_void;
type VkPhysicalDevice = *mut c_void;

const VK_SUCCESS: VkResult = 0;
const VK_ERROR_INITIALIZATION_FAILED: VkResult = -3;

const VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO: i32 = 47;
const VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO: i32 = 48;
const VK_LAYER_LINK_INFO: i32 = 0;
const VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES: i32 = 1000207000;
const VK_TRUE: VkBool32 = 1;

const VK_LAYER_INTERFACE_VERSION: u32 = 2;

const EXT_TIMELINE_SEMAPHORE: &[u8] = b"VK_KHR_timeline_semaphore\0";

type PFN_vkGetInstanceProcAddr = unsafe extern "C" fn(VkInstance, *const c_char) -> VkVoidFn;
type PFN_vkGetDeviceProcAddr = unsafe extern "C" fn(VkDevice, *const c_char) -> VkVoidFn;
type PFN_vkCreateInstance =
    unsafe extern "C" fn(*const c_void, *const c_void, *mut VkInstance) -> VkResult;
type PFN_vkCreateDevice = unsafe extern "C" fn(
    VkPhysicalDevice,
    *const VkDeviceCreateInfo,
    *const c_void,
    *mut VkDevice,
) -> VkResult;
type PFN_vkEnumerateDeviceExtensionProperties = unsafe extern "C" fn(
    VkPhysicalDevice,
    *const c_char,
    *mut u32,
    *mut VkExtensionProperties,
) -> VkResult;
type PFN_vkGetPhysicalDeviceProperties = unsafe extern "C" fn(VkPhysicalDevice, *mut c_void);

#[repr(C)]
#[derive(Clone, Copy)]
struct VkExtensionProperties {
    extension_name: [u8; 256],
    spec_version: u32,
}

const VK_API_VERSION_1_2: u32 = (1 << 22) | (2 << 12);

/* ------------------------------------------------------------------------- */
/* FFI layouts (verified against the system vulkan headers)                   */
/* ------------------------------------------------------------------------- */

/// Every Vulkan struct starts with `sType` + `pNext`; sized so the compiler
/// puts `p_next` at offset 8, like C.
#[repr(C)]
struct VkBase {
    s_type: i32,
    p_next: *mut c_void,
}

#[repr(C)]
struct VkLayerInstanceLink {
    p_next: *mut VkLayerInstanceLink,
    pfn_next_get_instance_proc_addr: *const c_void,
    pfn_next_get_physical_device_proc_addr: *const c_void,
}

#[repr(C)]
union LayerInstanceCreateInfoU {
    p_layer_info: *mut VkLayerInstanceLink,
    // Widest member of the C union (the layerDevice struct), keeps the layout.
    _pad: [u64; 2],
}

#[repr(C)]
struct VkLayerInstanceCreateInfo {
    s_type: i32,
    p_next: *mut c_void,
    function: i32,
    u: LayerInstanceCreateInfoU,
}

#[repr(C)]
struct VkLayerDeviceLink {
    p_next: *mut VkLayerDeviceLink,
    pfn_next_get_instance_proc_addr: *const c_void,
    pfn_next_get_device_proc_addr: *const c_void,
}

#[repr(C)]
union LayerDeviceCreateInfoU {
    p_layer_info: *mut VkLayerDeviceLink,
    _pad: [u64; 2],
}

#[repr(C)]
struct VkLayerDeviceCreateInfo {
    s_type: i32,
    p_next: *mut c_void,
    function: i32,
    u: LayerDeviceCreateInfoU,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkDeviceCreateInfo {
    s_type: i32,
    p_next: *mut c_void,
    flags: u32,
    queue_create_info_count: u32,
    p_queue_create_infos: *const c_void,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
    p_enabled_features: *const c_void,
}

#[repr(C)]
struct VkPhysicalDeviceTimelineSemaphoreFeatures {
    s_type: i32,
    p_next: *mut c_void,
    timeline_semaphore: VkBool32,
}

#[repr(C)]
pub struct VkNegotiateLayerInterface {
    s_type: i32,
    p_next: *mut c_void,
    loader_layer_interface_version: u32,
    pfn_get_instance_proc_addr: *const c_void,
    pfn_get_device_proc_addr: *const c_void,
    pfn_get_physical_device_proc_addr: *const c_void,
}

/* ------------------------------------------------------------------------- */
/* Downstream entry points. Unity only ever creates one Vulkan instance.      */
/* ------------------------------------------------------------------------- */

static G_INSTANCE: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static G_NEXT_GIPA: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static G_NEXT_GDPA: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

unsafe fn next_gipa() -> Option<PFN_vkGetInstanceProcAddr> {
    let p = G_NEXT_GIPA.load(Ordering::Acquire);
    if p.is_null() {
        None
    } else {
        Some(std::mem::transmute::<*mut c_void, PFN_vkGetInstanceProcAddr>(p))
    }
}

unsafe fn next_gdpa() -> Option<PFN_vkGetDeviceProcAddr> {
    let p = G_NEXT_GDPA.load(Ordering::Acquire);
    if p.is_null() {
        None
    } else {
        Some(std::mem::transmute::<*mut c_void, PFN_vkGetDeviceProcAddr>(
            p,
        ))
    }
}

/// Walk a `pNext` chain for the loader's instance `VK_LAYER_LINK_INFO` entry.
unsafe fn find_instance_link(mut cur: *mut c_void) -> Option<*mut VkLayerInstanceCreateInfo> {
    while !cur.is_null() {
        let base = cur as *const VkBase;
        let s_type = (*base).s_type;
        let p_next = (*base).p_next;

        if s_type == VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO {
            let chain = cur as *mut VkLayerInstanceCreateInfo;
            if (*chain).function == VK_LAYER_LINK_INFO {
                return Some(chain);
            }
        }
        cur = p_next;
    }
    None
}

/// Walk a `pNext` chain for the loader's device `VK_LAYER_LINK_INFO` entry.
unsafe fn find_device_link(mut cur: *mut c_void) -> Option<*mut VkLayerDeviceCreateInfo> {
    while !cur.is_null() {
        let base = cur as *const VkBase;
        let s_type = (*base).s_type;
        let p_next = (*base).p_next;

        if s_type == VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO {
            let chain = cur as *mut VkLayerDeviceCreateInfo;
            if (*chain).function == VK_LAYER_LINK_INFO {
                return Some(chain);
            }
        }
        cur = p_next;
    }
    None
}

/* ------------------------------------------------------------------------- */
/* vkCreateInstance: remember the downstream entry points                     */
/* ------------------------------------------------------------------------- */

unsafe extern "C" fn layer_CreateInstance(
    p_create_info: *const c_void,
    p_allocator: *const c_void,
    p_instance: *mut VkInstance,
) -> VkResult {
    if p_create_info.is_null() || p_instance.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    // pNext is at offset 8 of VkInstanceCreateInfo, same as VkBase.
    let base = p_create_info as *const VkBase;
    let chain = match find_instance_link((*base).p_next) {
        Some(c) => c,
        None => return VK_ERROR_INITIALIZATION_FAILED,
    };
    let link = (*chain).u.p_layer_info;
    if link.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let next_gipa_ptr = (*link).pfn_next_get_instance_proc_addr;
    if next_gipa_ptr.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    G_NEXT_GIPA.store(next_gipa_ptr as *mut c_void, Ordering::Release);
    /* Consume the link entry so the next layer sees its own. */
    (*chain).u.p_layer_info = (*link).p_next;

    let gipa: PFN_vkGetInstanceProcAddr = std::mem::transmute(next_gipa_ptr);
    let create_instance_ptr = gipa(
        ptr::null_mut(),
        b"vkCreateInstance\0".as_ptr() as *const c_char,
    );
    if create_instance_ptr.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let create_instance: PFN_vkCreateInstance = std::mem::transmute(create_instance_ptr);

    /* `pCreateInfo->pNext` keeps the loader's link entry: that is how the next
     * layer finds its own downstream entry points. We only advanced pLayerInfo
     * inside it, so the create info is forwarded unchanged. */
    let result = create_instance(p_create_info, p_allocator, p_instance);
    if result == VK_SUCCESS {
        G_INSTANCE.store(*p_instance, Ordering::Release);
        let gdpa_ptr = gipa(
            *p_instance,
            b"vkGetDeviceProcAddr\0".as_ptr() as *const c_char,
        );
        G_NEXT_GDPA.store(gdpa_ptr as *mut c_void, Ordering::Release);
    }
    result
}

/* ------------------------------------------------------------------------- */
/* vkCreateDevice: add the extension and the feature                          */
/* ------------------------------------------------------------------------- */

unsafe extern "C" fn layer_CreateDevice(
    gpu: VkPhysicalDevice,
    p_create_info: *const VkDeviceCreateInfo,
    p_allocator: *const c_void,
    p_device: *mut VkDevice,
) -> VkResult {
    if p_create_info.is_null() || p_device.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if G_NEXT_GIPA.load(Ordering::Acquire).is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    let chain = match find_device_link((*p_create_info).p_next) {
        Some(c) => c,
        None => return VK_ERROR_INITIALIZATION_FAILED,
    };
    let link = (*chain).u.p_layer_info;
    if link.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let next_gipa_ptr = (*link).pfn_next_get_instance_proc_addr;
    let next_gdpa_ptr = (*link).pfn_next_get_device_proc_addr;
    if next_gipa_ptr.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    /* Device commands must be forwarded to the next layer: the loader expects
     * every layer in the chain to provide `vkDestroyDevice` and friends, so
     * answering NULL leaves a hole it later calls. */
    G_NEXT_GDPA.store(next_gdpa_ptr as *mut c_void, Ordering::Release);
    (*chain).u.p_layer_info = (*link).p_next;

    let next_gipa: PFN_vkGetInstanceProcAddr = std::mem::transmute(next_gipa_ptr);
    let instance = G_INSTANCE.load(Ordering::Acquire);
    let create_device_ptr = next_gipa(instance, b"vkCreateDevice\0".as_ptr() as *const c_char);
    if create_device_ptr.is_null() {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let create_device: PFN_vkCreateDevice = std::mem::transmute(create_device_ptr);

    /* Keep the loader's link entry chain intact (see layer_CreateInstance). */
    let mut info = *p_create_info;

    /* Only touch a device that can actually provide timeline semaphore:
     * adding the extension to a device that does not advertise it makes
     * vkCreateDevice fail, which must never happen for unrelated apps when the
     * layer is active globally. */
    let (advertises_ext, core_1_2) = timeline_support(gpu, instance, next_gipa);

    /* 1. Extension name, appended when the application did not ask for it. */
    let ext = EXT_TIMELINE_SEMAPHORE.as_ptr() as *const c_char;
    let ext_count = if info.pp_enabled_extension_names.is_null() {
        0
    } else {
        info.enabled_extension_count as usize
    };
    let mut have_ext = false;
    for i in 0..ext_count {
        let n = *info.pp_enabled_extension_names.add(i);
        if !n.is_null() && CStr::from_ptr(n).to_bytes() == b"VK_KHR_timeline_semaphore" {
            have_ext = true;
            break;
        }
    }

    let mut new_names: Vec<*const c_char> = Vec::new();
    if advertises_ext && !have_ext {
        new_names.reserve(ext_count + 1);
        for i in 0..ext_count {
            new_names.push(*info.pp_enabled_extension_names.add(i));
        }
        new_names.push(ext);
        info.enabled_extension_count = (ext_count + 1) as u32;
        info.pp_enabled_extension_names = new_names.as_ptr();
    }

    /* 2. Enable the feature itself, in front of whatever the app chained. */
    let mut timeline = VkPhysicalDeviceTimelineSemaphoreFeatures {
        s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_TIMELINE_SEMAPHORE_FEATURES,
        p_next: info.p_next,
        timeline_semaphore: VK_TRUE,
    };
    if have_ext || advertises_ext || core_1_2 {
        info.p_next = &mut timeline as *mut _ as *mut c_void;
    }

    let result = create_device(gpu, &info, p_allocator, p_device);
    /* `new_names` stays alive until here, covering the downstream call. */
    drop(new_names);
    result
}

/// `(advertises VK_KHR_timeline_semaphore, Vulkan API >= 1.2)` for `gpu`.
unsafe fn timeline_support(
    gpu: VkPhysicalDevice,
    instance: VkInstance,
    next_gipa: PFN_vkGetInstanceProcAddr,
) -> (bool, bool) {
    let mut advertises = false;
    let enumerate_ptr = next_gipa(
        instance,
        b"vkEnumerateDeviceExtensionProperties\0".as_ptr() as *const c_char,
    );
    if !enumerate_ptr.is_null() {
        let enumerate: PFN_vkEnumerateDeviceExtensionProperties =
            std::mem::transmute(enumerate_ptr);
        let mut count = 0u32;
        if enumerate(gpu, ptr::null(), &mut count, ptr::null_mut()) == VK_SUCCESS && count > 0 {
            let mut props = vec![
                VkExtensionProperties {
                    extension_name: [0; 256],
                    spec_version: 0,
                };
                count as usize
            ];
            if enumerate(gpu, ptr::null(), &mut count, props.as_mut_ptr()) == VK_SUCCESS {
                for prop in props.iter().take(count as usize) {
                    let name = CStr::from_bytes_until_nul(&prop.extension_name)
                        .map(|s| s.to_bytes())
                        .unwrap_or(&[]);
                    if name == b"VK_KHR_timeline_semaphore" {
                        advertises = true;
                        break;
                    }
                }
            }
        }
    }

    let mut core_1_2 = false;
    let props_ptr = next_gipa(
        instance,
        b"vkGetPhysicalDeviceProperties\0".as_ptr() as *const c_char,
    );
    if !props_ptr.is_null() {
        let get_props: PFN_vkGetPhysicalDeviceProperties = std::mem::transmute(props_ptr);
        let mut buf = [0u32; 256];
        get_props(gpu, buf.as_mut_ptr() as *mut c_void);
        core_1_2 = buf[0] >= VK_API_VERSION_1_2;
    }

    (advertises, core_1_2)
}

/* ------------------------------------------------------------------------- */
/* proc-addr entry points                                                     */
/* ------------------------------------------------------------------------- */

#[no_mangle]
pub unsafe extern "C" fn layer_GetDeviceProcAddr(
    device: VkDevice,
    name: *const c_char,
) -> VkVoidFn {
    if name.is_null() {
        return ptr::null();
    }
    match next_gdpa() {
        Some(gdpa) => gdpa(device, name),
        None => ptr::null(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn layer_GetInstanceProcAddr(
    instance: VkInstance,
    name: *const c_char,
) -> VkVoidFn {
    if name.is_null() {
        return ptr::null();
    }
    match CStr::from_ptr(name).to_bytes() {
        b"vkGetInstanceProcAddr" => {
            return layer_GetInstanceProcAddr
                as unsafe extern "C" fn(VkInstance, *const c_char) -> VkVoidFn
                as VkVoidFn
        }
        b"vkGetDeviceProcAddr" => {
            return layer_GetDeviceProcAddr
                as unsafe extern "C" fn(VkDevice, *const c_char) -> VkVoidFn
                as VkVoidFn
        }
        b"vkCreateInstance" => {
            return layer_CreateInstance
                as unsafe extern "C" fn(*const c_void, *const c_void, *mut VkInstance) -> VkResult
                as VkVoidFn
        }
        b"vkCreateDevice" => {
            return layer_CreateDevice
                as unsafe extern "C" fn(
                    VkPhysicalDevice,
                    *const VkDeviceCreateInfo,
                    *const c_void,
                    *mut VkDevice,
                ) -> VkResult as VkVoidFn
        }
        _ => {}
    }
    match next_gipa() {
        Some(gipa) => gipa(instance, name),
        None => ptr::null(),
    }
}

/* ------------------------------------------------------------------------- */
/* Loader negotiation                                                         */
/* ------------------------------------------------------------------------- */

#[no_mangle]
pub unsafe extern "C" fn vkNegotiateLoaderLayerInterfaceVersion(
    layer_interface: *mut VkNegotiateLayerInterface,
) -> VkResult {
    if layer_interface.is_null()
        || (*layer_interface).loader_layer_interface_version < VK_LAYER_INTERFACE_VERSION
    {
        return VK_ERROR_INITIALIZATION_FAILED;
    }

    (*layer_interface).loader_layer_interface_version = VK_LAYER_INTERFACE_VERSION;
    (*layer_interface).pfn_get_instance_proc_addr = layer_GetInstanceProcAddr
        as unsafe extern "C" fn(VkInstance, *const c_char) -> VkVoidFn
        as VkVoidFn;
    (*layer_interface).pfn_get_device_proc_addr = layer_GetDeviceProcAddr
        as unsafe extern "C" fn(VkDevice, *const c_char) -> VkVoidFn
        as VkVoidFn;
    (*layer_interface).pfn_get_physical_device_proc_addr = ptr::null();
    VK_SUCCESS
}
