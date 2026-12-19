#!/usr/bin/env python3
"""Validate the XR display provider registration without Unity.

Builds a fake `IUnityInterfaces` whose `GetInterface` returns a fake
`IUnityXRDisplayInterface` (one vtable slot = `RegisterDisplayProvider`), then
calls the real `UnityPluginLoad` from the shipped library and checks that:

  * the GUID we ask for is the one we extracted,
  * the plugin name and display id match `UnitySubsystemsManifest.json`,
  * the provider struct is 5 pointers with 4 callbacks,
  * the lifecycle callbacks are callable and reach the shim.

Run:  python3 tools/verify_display_provider.py
"""

import ctypes
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
LIB = os.path.join(
    HERE, "..", "..", "..",
    "Packages", "com.unity.xr.openxr", "Runtime", "linux", "x64", "libUnityOpenXR.so",
)
LIB = os.path.normpath(LIB)

GUID_HIGH = 0x940E64D2E52243EC
GUID_LOW = 0xA348F3026B1B1193

GET_INTERFACE = ctypes.CFUNCTYPE(ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint64, ctypes.c_uint64)
REGISTER = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_void_p, ctypes.c_char_p,
                            ctypes.c_char_p, ctypes.c_void_p)

captured = {}


def main() -> int:
    if not os.path.isfile(LIB):
        print(f"FAIL: library not found at {LIB}")
        return 1

    lib = ctypes.CDLL(LIB)

    # --- fake display interface: vtable[0] = RegisterDisplayProvider ---------
    @REGISTER
    def register_display_provider(this, plugin_name, display_id, provider):
        captured["plugin"] = plugin_name.decode() if plugin_name else None
        captured["display"] = display_id.decode() if display_id else None
        captured["provider"] = provider

        # Read the provider: 5 pointers.
        fields = ctypes.cast(provider, ctypes.POINTER(ctypes.c_void_p * 5)).contents
        captured["context"] = fields[0]
        captured["callbacks"] = [fields[i] for i in range(1, 5)]
        return 0  # kUnitySubsystemErrorCodeSuccess

    fake_display_vtable = (ctypes.c_void_p * 1)(ctypes.cast(register_display_provider, ctypes.c_void_p))
    fake_display_iface = ctypes.cast(fake_display_vtable, ctypes.c_void_p)

    # --- fake IUnityInterfaces: vtable[0] = GetInterface --------------------
    @GET_INTERFACE
    def get_interface(this, guid_high, guid_low):
        captured["asked_guid"] = (guid_high, guid_low)
        if guid_high == GUID_HIGH and guid_low == GUID_LOW:
            return fake_display_iface.value
        return None

    fake_interfaces_vtable = (ctypes.c_void_p * 2)(ctypes.cast(get_interface, ctypes.c_void_p), None)
    fake_interfaces = ctypes.cast(fake_interfaces_vtable, ctypes.c_void_p)

    # --- call the real entry point -----------------------------------------
    lib.UnityPluginLoad.argtypes = [ctypes.c_void_p]
    lib.UnityPluginLoad(fake_interfaces)

    failures = []

    if captured.get("asked_guid") != (GUID_HIGH, GUID_LOW):
        failures.append(f"wrong GUID requested: {captured.get('asked_guid')}")
    if captured.get("plugin") != "OpenXR XR Plugin":
        failures.append(
            f"plugin name {captured.get('plugin')!r} != 'OpenXR XR Plugin' "
            "(the name Unity's own plugin registers with)"
        )
    if captured.get("display") != "OpenXR Display":
        failures.append(f"display id {captured.get('display')!r} != 'OpenXR Display'")
    if captured.get("provider") is None:
        failures.append("RegisterDisplayProvider was never called")

    callbacks = captured.get("callbacks") or []
    if len(callbacks) != 4 or any(not cb for cb in callbacks):
        failures.append(f"expected 4 non-null callbacks, got {callbacks}")

    # Invoke Initialize/Start to prove the thunks are callable and wired.
    if not failures:
        proto = ctypes.CFUNCTYPE(None, ctypes.c_void_p, ctypes.c_void_p)
        for index, name in enumerate(("Initialize", "Start", "Stop", "Shutdown")):
            fn = proto(callbacks[index])
            try:
                fn(captured["context"], ctypes.c_void_p(0xDEAD0000 + index))
            except Exception as exc:  # noqa: BLE001
                failures.append(f"{name} callback raised: {exc}")

    if failures:
        print("FAIL")
        for f in failures:
            print(f"  - {f}")
        return 1

    print("OK  display provider registered")
    print(f"    guid asked   : {GUID_HIGH:016x}/{GUID_LOW:016x}")
    print(f"    plugin/display: {captured['plugin']} / {captured['display']}")
    print(f"    provider      : context + {len(callbacks)} callbacks (40 bytes)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
