# VK_KHR_timeline_semaphore layer for SteamVR's OpenXR runtime

Unity's `VkDevice` does not enable `VK_KHR_timeline_semaphore`, and
`IUnityGraphicsVulkan` offers no way for a plugin to add device extensions.

SteamVR's OpenXR runtime (`vrclient.so`) calls `vkWaitSemaphoresKHR` on every
composited frame. It resolves the name through `vkGetInstanceProcAddr`, which
returns a loader trampoline even when the device does not provide the command;
that trampoline reads slot `0x828` of the device dispatch table, finds NULL and
executes `jmp *%rax` to address 0. Symptom: the process dies with SIGSEGV
inside `vrclient.so` on the first frame after the session becomes VISIBLE.

This layer is the smallest thing that fixes it: it intercepts `vkCreateDevice`,
appends `VK_KHR_timeline_semaphore` to the enabled extension list, turns on
`timelineSemaphore` through `VkPhysicalDeviceTimelineSemaphoreFeatures`, and
forwards everything else untouched.

It is written in Rust (`src/lib.rs`, crate `unityopenxr_timeline_layer`) and
builds as an independent cdylib named `libVkLayer_unityopenxr_timeline.so`.

## Install

```sh
./build.sh
```

That writes, into `$XDG_DATA_HOME/vulkan/implicit_layer.d`:

- `libVkLayer_unityopenxr_timeline.so`
- `VkLayer_unityopenxr_timeline.json`

## Activate

The layer is an implicit layer active by default for the current user; opt out
with `UNITY_OPENXR_SHIM_NO_VULKAN_LAYER=1`. It only modifies a `VkDevice` when
the physical device advertises `VK_KHR_timeline_semaphore` (or is Vulkan 1.2+),
so it is safe for every other Vulkan application.

## Verify

`probe.c` creates a device *without* asking for the extension and reports
whether the entry points exist:

```sh
gcc -O1 -o /tmp/probe probe.c -lvulkan
/tmp/probe                                          # MISSING / MISSING
UNITY_OPENXR_SHIM_VULKAN_LAYER=1 /tmp/probe        # present / present
```

Inside the editor the shim logs the same thing once per process:

```
vk init: device fn vkWaitSemaphoresKHR -> 0x...
vk init: dispatch[0x828] (vkWaitSemaphoresKHR) = 0x...
```

The second line must not report `<-- NULL`, otherwise SteamVR will crash.

## Notes

- The layer keeps the loader's `VK_LAYER_LINK_INFO` entry in the `pNext` chain
  (advancing only `u.pLayerInfo`); replacing `pNext` breaks the next layer.
- `vkGetDeviceProcAddr` must forward to the next layer. Returning NULL for
  every device command leaves a hole the loader later calls, which crashes in
  `vkDestroyDevice`.
- Implicit layer manifests are ignored by the loader unless they declare
  `disable_environment`.
