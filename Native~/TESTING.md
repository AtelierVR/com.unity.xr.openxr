# Tester le shim OpenXR natif dans Unity Editor (Linux)

## 1. Ce qui est déjà configuré dans ce projet

| Élément | État |
|---|---|
| `Assets/XR/Loaders/Open XR Loader.asset` | ✅ présent |
| `Standalone Providers` → `m_Loaders` | ✅ contient **uniquement** Open XR Loader |
| `Standalone Settings` → `m_InitManagerOnStart` | ✅ `1` (XR démarre seul au Play) |
| Profils manettes actifs | ✅ Valve Index, HTC Vive (+ Tracker), Meta Quest, Hand Interaction |
| `Packages/com.unity.xr.openxr/Runtime/linux/x64/libUnityOpenXR.so` | ✅ (147/147 symboles) |
| `RuntimeLoaders/linux/x64/libopenxr_loader.so` | ✅ RPATH `$ORIGIN` + shim `libjsoncpp.so.26` |

Rien à faire dans l'UI **XR Plug-in Management** : OpenXR est déjà le loader par
défaut du target Standalone. Au Play, il est le seul candidat, donc il démarre.

## 2. Prérequis système (les deux seuls points qui ne dépendent pas du code)

### a) Manifest du runtime SteamVR

Le manifest OpenXR de SteamVR contient un **chemin relatif**, que la spec
interprète depuis le dossier du `.json` — donc cassé :

```
~/.config/openxr/1/active_runtime.json
  "library_path": "bin/linux64/vrclient.so"
  → résolu vers ~/.config/openxr/1/bin/...  ❌ n'existe pas
```

Correctif (déjà appliqué sur cet poste) :

```json
{
  "file_format_version": "1.0.0",
  "runtime": {
    "name": "SteamVR",
    "VALVE_runtime_is_steamvr": true,
    "library_path": "/home/<user>/.local/share/Steam/steamapps/common/SteamVR/bin/linux64/vrclient.so"
  }
}
```

> SteamVR peut réécrire ce fichier à chaque lancement : si ça recasse, refaire
> le remplacement par un chemin **absolu**.

Symptôme avant correctif :
```
RuntimeInterface::LoadRuntime skipping manifest file .../active_runtime.json,
failed to load .../bin/linux64/vrclient.so
```

### b) Casque connecté

SteamVR refuse **toute** connexion tant qu'aucun HMD n'est détecté :

```
Refusing connect from ...: because VRInitError_Driver_WirelessHmdNotConnected
[Info] - No connected devices found. Returning best error
        VRInitError_Driver_WirelessHmdNotConnected
```

Les dongles Valve (`28de:2101`) seuls ne suffisent pas : c'est le **casque**
qui doit être allumé et appairé.

## 3. Diagnostic rapide

Le shim dispose d'un mode debug sans recompilation :

Trois façons de l'activer, par ordre de praticité :

| Méthode | Commande | Persiste |
|---|---|---|
| Menu Unity | `Tools / OpenXR (Linux) / Debug Logging` | ✅ via `EditorPrefs` |
| Variable d'environnement | `UNITY_OPENXR_SHIM_DEBUG=1 <unity>` | ❌ |
| Compilation | `cargo build --release --features debug` | ✅ (toujours actif) |

Le menu appelle `unity_openxr_SetDebug(bool)` côté natif, qui l'emporte
sur la variable d'environnement et survit aux rechargements de domaine
(`[InitializeOnLoadMethod]` réapplique la préférence).

Le même état est lisible par `unity_openxr_GetDebug()`.

Test direct sans Unity :

```sh
python3 -c "
import ctypes
lib = ctypes.CDLL('Runtime/linux/x64/libUnityOpenXR.so')
lib.unity_openxr_GetDebug.restype = ctypes.c_bool
lib.unity_openxr_SetDebug(True)
print('debug =', lib.unity_openxr_GetDebug())
"
```

On doit voir, dans la console Unity :

```
[unity_openxr_shim] loaded OpenXR loader: .../RuntimeLoaders/linux/x64/libopenxr_loader.so
```

Puis **aucune** ligne `xrCreateInstance failed`.

Test hors Unity (plus rapide à itérer) :

```sh
cd Packages/com.unity.xr.openxr
UNITY_OPENXR_SHIM_DEBUG=1 python3 -c "
import ctypes
lib = ctypes.CDLL('Runtime/linux/x64/libUnityOpenXR.so')
lib.NativeConfig_SetApplicationInfo(b'App', b'1.0.0', 0, b'Unity')
lib.session_RequestOpenXRApiVersion(1,0,0)
print('Initialize ->', lib.session_InitializeSession())
print('GetSystem  ->', lib.session_GetSystem())
"
```

## 4. État de la chaîne (mesuré)

Testée hors Unity, du bas vers le haut :

```
Instance   -> 1   xrCreateInstance OK
System     -> 1   xrGetSystem OK
CreateSess -> 0   graphics binding unavailable:
                  Unity Vulkan device not available
```

Les deux premiers étages fonctionnent réellement contre SteamVR. Le troisième
échoue **par conception** : `xrCreateSession` exige le `VkDevice` d'Unity, qui
n'arrive que par `UnityPluginLoad` — donc uniquement en Play Mode. Ce n'est pas
un bug, c'est l'ordre normal d'OpenXR.

## 5. Ce que fait la lib en Play Mode (stage 6)

- création de la swapchain stéréo à la taille recommandée par le runtime
- `xrAcquireSwapchainImage` + `xrWaitSwapchainImage` à chaque frame
- soumission d'un `CompositionLayerProjection` (pose/FOV par œil + sous-rect
  gauche/droite de l'image partagée) dans `xrEndFrame`
- `xrReleaseSwapchainImage` après l'envoi ; aucune soumission si
  `should_render` est faux (évite le flicker sur image périmée)

## 6. Stage 7 — images de swapchain exposées

La lib publie désormais les vrais `VkImage` de la swapchain pour que le côté
Unity puisse copier son rendu dedans :

```c
bool unity_openxr_GetSwapchainImage(int eye, uint64_t* out_image,
                                          uint32_t* out_width, uint32_t* out_height);
int  unity_openxr_GetSwapchainImageFormat(void);  // VkFormat, 0 hors session
```

Utilisation côté C# (thread graphique, après le rendu, avant `xrEndFrame`) :

```csharp
if (Native.GetSwapchainImage(eye, out var vkImage, out var w, out var h)) {
    // vkImage = image OpenXR acquise pour cette frame
    // blit du RenderTexture Unity -> vkImage, puis la soumission a lieu
}
```

Ces deux points d'entrée sont **additifs** : l'ABI Unity reste à 147/147.

## 7. Comportement aligné sur la vraie lib Unity

La vraie `libUnityOpenXR.so` (Android arm64, seule archi livrée par Unity) a été
analysée pour reproduire son fonctionnement. Point important : **Unity ne lit
pas l'image de swapchain OpenXR** — c'est l'inverse.

```
1. Unity alloue ses textures VR et appelle
   Display_CreateTexture(UnityXRRenderTextureDesc, out id)
2. La lib enregistre l'id (et le VkImage si Unity en fournit un)
3. La lib résout l'image avec GetNativeTexturePtr(swapchainImage)
4. Le layer de projection pointe sur cette image
```

`Display_CreateTexture` / `Display_DestroyTexture` sont donc maintenant de vraies
implémentations (`src/textures.rs` + `src/ffi.rs`), plus des stubs.

Layout vérifié identique à celui qu'Unity marshale côté C# :

| Champ | Offset | Taille |
|---|---|---|
| `colorFormat` | 0 | 4 (+4 pad) |
| `color` | 8 | 16 |
| `depthFormat` | 24 | 4 (+4 pad) |
| `depth` | 32 | 16 |
| `shadingRateFormat` | 48 | 4 (+4 pad) |
| `shadingRate` | 56 | 16 |
| `width` | 72 | 4 |
| `height` | 76 | 4 |
| `textureArrayLength` | 80 | 4 |
| `flags` | 84 | 4 |
| **total** | | **88** |

Vérifié de l'extérieur : une struct `ctypes` bâtie sur le layout C# fait bien
88 octets, et `Display_CreateTexture` → id 1 → `Display_DestroyTexture` → 1.

Règles reproduites :
- ids commencent à **1** (`0` = `kUnityXRRenderTextureIdDontCare`)
- rejet d'une taille nulle ou d'un format inconnu → `false`
- `color.nativePtr == null` ⇒ Unity possède l'image (on ne fait que réserver l'id)
- `textureArrayLength == 0` ⇒ traité comme 1

## 8. Stage 9 — blit GPU

`src/vk_blit.rs` (logique pure) + `src/vk_engine.rs` (appels Vulkan) exécutent
la copie `RenderTexture Unity -> image de swapchain` avant chaque `xrEndFrame`.

Aucune dépendance Vulkan n'est ajoutée : les entry points sont résolus via le
`vkGetInstanceProcAddr` qu'Unity fournit dans `UnityPluginLoad`, donc on parle
toujours **à l'instance d'Unity**. Résolus : `GetDeviceQueue`,
`CreateCommandPool`, `AllocateCommandBuffers`, `Begin/EndCommandBuffer`,
`CmdPipelineBarrier`, `CmdBlitImage`, `QueueSubmit`, `QueueWaitIdle`,
`DestroyCommandPool`.

Séquence par frame :

```
barrière  src : UNDEFINED        -> TRANSFER_SRC_OPTIMAL
barrière  dst : UNDEFINED        -> TRANSFER_DST_OPTIMAL
vkCmdBlitImage  (LINEAR si redimensionnement)
barrière  dst : TRANSFER_DST     -> COLOR_ATTACHMENT_OPTIMAL
vkQueueSubmit + vkQueueWaitIdle   (le runtime lit l'image a xrEndFrame)
```

Décisions couvertes par des tests, sans GPU : copie inutile si même image,
formats incompatibles, extent nulle, découpage stéréo côte-à-côte (les deux
moitiés pavent exactement l'image sans recouvrement).

Comportement en cas de problème : le blit est **best effort**. Si le moteur ne
peut pas s'initialiser, la frame est quand même soumise et la raison est
disponible via `vk_engine::unavailable_reason()` (visible en mode debug).

## 8b. Incident : boucle de crash SteamVR (résolu)

Symptômes : `vrcompositor` en SIGSEGV, `vrserver` en SIGABRT sur `ThreadWatchdog`,
redémarrages en boucle de SteamVR.

Log décisif (`~/.steam/steam/logs/vrcompositor.txt`) :

```
Error: Aborting WaitForPresent after 1.000000 seconds! TimeSinceLastVSync: ...
Warning - WaitForAcquire timed out (FAILED); rendering the next frame
          before the driver took the sync texture
```

Répété une fois par seconde, indéfiniment.

**Cause** : le blit appelait `vkQueueWaitIdle` après chaque copie. Ça sérialise
toute la queue graphique qu'Unity partage avec SteamVR à chaque frame. Le
compositor ne pouvait plus prendre la texture de sync, dépassait son timeout,
et le watchdog finissait par tuer `vrserver`.

**Correctif** : `vkQueueWaitIdle` supprimé du chemin de frame. OpenXR ordonne
déjà la copie avant la lecture de l'image (`xrReleaseSwapchainImage` /
`xrEndFrame` sur la même queue), donc attendre n'apportait rien et bloquait tout.

Si le crash réapparaît, vérifier dans cet ordre :
1. `grep 'Aborting WaitForPresent' ~/.steam/steam/logs/vrcompositor.txt`
2. `coredumpctl list` → chercher `vrcompositor` / `vrserver`
3. en mode debug, la ligne `blit: ...` doit apparaître au plus une fois par frame

## 8c. Incident : crash Unity à `session_BeginSession` (résolu)

`coredumpctl` sur le processus Unity :

```
Signal: 11 (SEGV)  si_code: SI_USER
#0 kill
#1 HandleSignal
#4 burst_signal_handler
#9 UnityOpenXR::shim::Shim::begin_session
```

`SI_USER` signifie qu'un signal a été **envoyé explicitement**, pas qu'une
adresse a été déréférencée : c'est un `panic!` Rust qui déroulait à travers
la frontière `extern "C"`, comportement indéfini qui fait `abort()` le
processus. Unity n'y survit pas.

**Deux correctifs**

1. Plus aucune panique possible dans le chemin de frame : l'`expect()` qui
   supposait une swapchain vivante est remplacé par une sortie propre.
2. Barrière `ffi::guarded(default, || ...)` sur les entry points de cycle de
   vie (`CreateSessionIfNeeded`, `BeginSession`, `EndSession`). Une panique est
   attrapée, journalisée, et la fonction renvoie sa valeur par défaut au lieu
   de tuer l'éditeur.

Vérifié : pas de `panic = "abort"` dans `Cargo.toml`, donc `catch_unwind` est
efficace.

## 9. Limites connues

- Le blit suppose qu'Unity expose son `VkImage` via
  `UnityXRRenderTextureDesc.color.nativePtr`. Si Unity passe
  `kUnityXRRenderTextureIdDontCare`, il n'y a rien à copier et la lib laisse
  l'image intacte.
- La synchronisation utilise `vkQueueWaitIdle` : correct mais pas optimal.
  À remplacer par un sémaphore quand le chemin sera validé sur casque.
- Tracking limité aux poses fournies par la session.
- Stubs explicites : fovéation, hand mesh, Android XR.

## 10. Reconstruire le plugin natif

```sh
cd Packages/com.unity.xr.openxr/Native~
./install.sh
```

`install.sh` compile puis installe **atomiquement** (écriture d'un fichier
voisin + `mv`). C'est important : un `cp` sur un chemin qu'Unity a mappé
tronque le fichier en place, et le processus exécute ensuite des pages qui ont
changé sous lui — d'où un `SIGSEGV` dans l'éditeur sans pile exploitable.

> ⚠️ **Redémarrer Unity entièrement**, pas seulement le Play mode. La
> bibliothèque native est chargée **une fois par processus** : relancer Play
> réutilise l'image déjà mappée. Pour vérifier :
>
> ```sh
> ps -o lstart= -p $(pgrep -f Unity.real | head -1)
> ls -la --time-style=+%H:%M:%S \
>   ../Packages/com.unity.xr.openxr/Runtime/linux/x64/libUnityOpenXR.so
> ```
>
> Si le `.so` est plus récent que le démarrage du process, Unity n'utilise pas
> encore ta build.

## 11. `IUnityInterfaces::GetInterface` ABI (root cause, 2026-04)

`IUnityXRDisplayInterface` came back NULL for the correct GUID because the
*calling convention*, not the GUID, was wrong.

Disassembly of `libXRSDKOpenVR.so`
(`UnityInterfaces::GetInterface<IUnityXRDisplayInterface>()`, 0x351dc):

```
mov  (%rax),%rbx   ; rbx = slot 0 of the interface table
lea  -0x30(%rbp),%rax
mov  %rax,%rdi     ; rdi = &guid   (BY REFERENCE, and no `this`)
call *%rbx
```

Unity 6 therefore asks `void* GetInterface(const UnityInterfaceGUID&)`. The
old header form `GetInterface(this, guid_by_value)` puts `this` in rdi, so
Unity reads 16 bytes of the *interface object* as the GUID, never matches and
returns NULL — for **every** interface, which is also why
`IUnityGraphicsVulkan` "was unavailable".

`unity_vulkan::fetch_interface()` now tries the by-reference form first and
falls back to the by-value form, so both ABI generations work. Both calls are
memory-safe in either interpretation.

`UnityInterfaceGUID` field order is confirmed by the constructor
(`UnityInterfaceGUID(unsigned long long, unsigned long long)`, 0x2acea):
argument 1 lands at offset 0 (`high`), argument 2 at offset 8 (`low`).

### `IUnityGraphicsVulkan unavailable` is not a bug when Unity runs GLCore
The editor here uses OpenGL (`[XR] [OpenVR] OpenGL Native Color Texture …`),
so Unity has no Vulkan device to hand over and the WARN is expected. Force
Vulkan with `-force-vulkan` when the Vulkan blit path must be exercised.
