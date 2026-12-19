#!/usr/bin/env bash
# Build the shim and install it into the Unity package.
#
# The install is *atomic* (write a sibling file, then rename) on purpose:
# `cp` onto a path a running Unity has mapped truncates the file in place and
# the process then executes pages that changed underneath it. That shows up as a
# SIGSEGV in the editor with no useful stack, and it bit us once already.
#
# A running editor still keeps the old image mapped: restarting Unity (not just
# Play mode) is required for the new library to be used.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
pkg_rel="../Runtime/linux/x64"
pkg="$(cd "$here/$pkg_rel" && pwd)"
target="$pkg/libUnityOpenXR.so"

cargo build --release --workspace --manifest-path "$here/Cargo.toml"

src="$here/target/release/libUnityOpenXR.so"
tmp="$target.new.$$"
cp "$src" "$tmp"
strip --strip-debug "$tmp"
chmod 755 "$tmp"
mv -f "$tmp" "$target"   # atomic rename: new inode, old mapping intact

echo "installed: $target"

# Unity's XR Hands provider P/Invokes "UnityOpenXRHands". The package ships
# that native library for every platform except Linux, so link the shim under
# that name: the hand trackers must be created on the shim's own XrSession, so
# both names have to resolve to the same loaded object (a symlink guarantees
# that; a copy would give the process two sets of shim globals).
hands="$pkg/libUnityOpenXRHands.so"
ln -sfn libUnityOpenXR.so "$hands.new.$$"
mv -f "$hands.new.$$" "$hands"
echo "linked: $hands -> libUnityOpenXR.so"

# Implicit Vulkan layer (SteamVR needs VK_KHR_timeline_semaphore on Unity's device).
"$here/vulkan_timeline_layer/build.sh"

echo "restart Unity (full restart, not Play mode) to load it."
