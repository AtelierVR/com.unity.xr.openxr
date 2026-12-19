#!/bin/sh
# Build the timeline-semaphore layer into the per-user implicit layer folder.
#
# The layer is active by default (opt-out: UNITY_OPENXR_SHIM_NO_VULKAN_LAYER=1)
# and only modifies devices that advertise timeline semaphore, so enabling it
# globally is safe for other Vulkan applications.
set -eu

HERE="$(cd "$(dirname "$0")" && pwd)"
OUT_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/vulkan/implicit_layer.d"
TARGET_DIR="$HERE/../target"
SO_NAME="libVkLayer_unityopenxr_timeline.so"
SO="$OUT_DIR/$SO_NAME"

mkdir -p "$OUT_DIR"

CARGO_TARGET_DIR="$TARGET_DIR" cargo build --release --manifest-path "$HERE/Cargo.toml"
install -m 755 "$TARGET_DIR/release/$SO_NAME" "$SO"

cat > "$OUT_DIR/VkLayer_unityopenxr_timeline.json" <<EOF
{
    "file_format_version": "1.1.2",
    "layer": {
        "name": "VK_LAYER_UNITYOPENXR_timeline",
        "type": "GLOBAL",
        "library_path": "$SO",
        "api_version": "1.1.0",
        "implementation_version": "1",
        "description": "Enable VK_KHR_timeline_semaphore on devices created by an app that does not ask for it (SteamVR's OpenXR runtime requires it)",
        "functions": {
            "vkGetInstanceProcAddr": "layer_GetInstanceProcAddr",
            "vkGetDeviceProcAddr": "layer_GetDeviceProcAddr",
            "vkNegotiateLoaderLayerInterfaceVersion": "vkNegotiateLoaderLayerInterfaceVersion"
        },
        "disable_environment": {
            "UNITY_OPENXR_SHIM_NO_VULKAN_LAYER": "1"
        }
    }
}
EOF

echo "built $SO"
echo "wrote   $OUT_DIR/VkLayer_unityopenxr_timeline.json"
