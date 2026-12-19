#if UNITY_EDITOR
using UnityEditor;
using UnityEngine;
using System.Runtime.InteropServices;

namespace UnityEditor.XR.OpenXR
{
    /// <summary>
    /// Editor menu for the native OpenXR shim's diagnostics.
    ///
    /// The shim writes its tracing to stderr, which is what this toggles. It is
    /// the same switch as the <c>UNITY_OPENXR_SHIM_DEBUG</c> environment
    /// variable, but reachable without restarting the editor.
    /// </summary>
    internal static class ShimDebugMenu
    {
        const string k_Library = "UnityOpenXR";
        const string k_PrefKey = "OpenXR.Shim.DebugLogging";
        const string k_MenuPath = "Tools/OpenXR/Debug Logging";

        [DllImport(k_Library, EntryPoint = "unity_openxr_SetDebug")]
        static extern void SetDebug([MarshalAs(UnmanagedType.I1)] bool enabled);

        [DllImport(k_Library, EntryPoint = "unity_openxr_GetDebug")]
        [return: MarshalAs(UnmanagedType.U1)]
        static extern bool GetDebug();

        /// <summary>Value the user asked for; survives restarts through EditorPrefs.</summary>
        static bool Wanted => EditorPrefs.GetBool(k_PrefKey, false);

        static bool IsSupportedEditor => Application.platform == RuntimePlatform.LinuxEditor;

        /// <summary>
        /// Push the saved preference once, after the editor finished loading.
        ///
        /// <para>
        /// Deliberately <b>not</b> an <c>[InitializeOnLoadMethod]</c>: touching the
        /// native library from the editor loads the plugin outside Unity's own
        /// plugin path, and Unity then refuses the display provider registration
        /// with <c>kUnitySubsystemErrorCodeFailure</c> when XR starts. The shim
        /// must be loaded by Unity, so the preference is only pushed when the
        /// user actually asks for it.
        /// </para>
        /// </summary>
        static void Push()
        {
            TrySetNative(Wanted, out _);
        }

        [MenuItem(k_MenuPath, false, 1200)]
        static void Toggle()
        {
            // The preference is written first and is the source of truth: the
            // native flag is per process and resets on restart.
            var next = !Wanted;
            EditorPrefs.SetBool(k_PrefKey, next);

            if (TrySetNative(next, out var error))
            {
                Debug.Log($"[OpenXR Shim] Debug logging {(next ? "enabled" : "disabled")}. " +
                          "Native diagnostics are written to the editor's stderr.");
            }
            else
            {
                Debug.LogWarning($"[OpenXR Shim] Debug logging set to {next} in preferences, " +
                                 $"but the native shim is not reachable yet ({error}). " +
                                 "It will be applied when XR starts.");
            }

            Menu.SetChecked(k_MenuPath, next);
        }

        [MenuItem(k_MenuPath, true)]
        static bool ToggleValidate()
        {
            // The tick reflects the preference, never the native state: the
            // native flag resets with the process, the preference does not.
            Menu.SetChecked(k_MenuPath, IsSupportedEditor && Wanted);
            return IsSupportedEditor;
        }

        /// <summary>Reports the preference, the live native state and the env var.</summary>
        [MenuItem("Tools/OpenXR/Debug Logging Status", false, 1201)]
        static void ReportStatus()
        {
            var nativeKnown = TryGetNative(out var native);
            Debug.Log($"[OpenXR Shim] preference={Wanted}; " +
                      $"native={(nativeKnown ? native.ToString() : "unreachable")}; " +
                      $"UNITY_OPENXR_SHIM_DEBUG=" +
                      $"{System.Environment.GetEnvironmentVariable("UNITY_OPENXR_SHIM_DEBUG") ?? "(unset)"}");
        }

        static bool TrySetNative(bool enabled, out string error)
        {
            try
            {
                SetDebug(enabled);
                error = null;
                return true;
            }
            catch (System.Exception e)
            {
                // Library not loaded yet, or not a build of the shim for this platform.
                error = e.Message;
                return false;
            }
        }

        static bool TryGetNative(out bool enabled)
        {
            enabled = false;
            try
            {
                enabled = GetDebug();
                return true;
            }
            catch (System.Exception)
            {
                return false;
            }
        }
    }
}
#endif
