# unity_openxr_shim

Remplacement natif en Rust de `libUnityOpenXR.so` (OpenXR Plugin), destiné aux
plateformes où Unity ne livre pas de loader — **actuellement Linux x64**.

Unity ne livre cette bibliothèque que pour Android (arm64), Windows et macOS.
Ce crate fournit la même ABI C afin que la couche C#
(`[DllImport("UnityOpenXR")]`) se résolve sur les plateformes non couvertes.
L'emplacement `Native~/` et le crate sont neutres vis-à-vis de la plateforme
pour en accueillir d'autres plus tard.

Le workspace contient aussi `vulkan_timeline_layer`, une couche Vulkan implicite
requise par le runtime SteamVR (buildée et installée par `install.sh`).

## État actuel

| Partie | État |
|---|---|
| Couverture des symboles | **147/147** entry points Unity exportés |
| `dlopen` / `dlsym` | ✅ aucun `EntryPointNotFoundException` possible |
| Bootstrap (`NativeConfig_*`, `SetProcAddressPtrAndLoadStage1`) | ✅ implémenté |
| `session_InitializeSession` → `xrCreateInstance` | ✅ chaîne jusqu'au runtime |
| `session_GetSystem` → `xrGetSystem` | ✅ |
| Introspection runtime/extensions (`unity_ext_*`) | ✅ live-backed |
| Machine à états Unity (session, frame loop, events) | ✅ **testée unitairement** |
| Tracking contrôlleurs / trackers (`OpenXRInputProvider_*`) | ✅ câblé sur la session |
| `messagepump_PumpMessageLoop` → `xrPollEvent` | ✅ live-backed |
| Interop Unity Vulkan (`UnityPluginLoad`, `IUnityGraphicsVulkanV2`) | ✅ **testée** |
| Session Vulkan (`XrGraphicsBindingVulkanKHR`) | ✅ stage 3 |
| Frame loop réelle (`xrWaitFrame/BeginFrame/LocateViews/EndFrame`) | ✅ |
| Swapchains par œil (`XrSwapchain`, acquire/wait/release) | ✅ stage 4 |
| Soumission `CompositionLayerProjection` dans `xrEndFrame` | ✅ |
| Composition layers (`ext_composition_layers_*`) | ✅ stage 5 — registre + ordre des couches |
| Texture ids Unity (`ext_compositor_layers_*`) | ✅ stage 5 |
| Lien swapchain → `RenderTexture` Unity | ⚠️ ids attribués, image pas encore partagée |
| Composition layers (`ext_composition_layers_*`) | ✅ stage 5 |
| Recherche du loader OpenXR (`loader.rs`) | ✅ `XR_LOADER_PATH` + copie du paquet + fallback système |
| Mode debug (journal stderr) | ✅ `--features debug` **ou** `UNITY_OPENXR_SHIM_DEBUG=1` |
| Fovéation, mains, Android XR | ❌ stubs explicites |

Les stubs échouent **proprement** (`XR_ERROR_FUNCTION_UNSUPPORTED`) plutôt que de
prétendre supporter une fonctionnalité : les flags de fonctionnalités d'Unity
restent donc sincères.

## Installation dans le paquet Unity (pour tester soi-même)

Le binaire est déjà copié dans `Packages/com.unity.xr.openxr/Runtime/linux/x64/` :

```
Packages/com.unity.xr.openxr/
├── Runtime/linux/x64/libUnityOpenXR.so       <- cette bibliothèque (Linux64, x86_64)
├── Runtime/linux/x64/libUnityOpenXR.so.meta  <- PluginImporter: Editor + Linux64 activés
└── RuntimeLoaders/linux/x64/libopenxr_loader.so   <- loader livré par Unity
```

Rebuild + réinstaller (shim + couche Vulkan) :

```sh
cd Packages/com.unity.xr.openxr/Native~
./install.sh
```

La bibliothèque retrouve le loader toute seule, dans cet ordre :
1. `XR_LOADER_PATH` (override explicite),
2. `../../../../RuntimeLoaders/linux/x64/libopenxr_loader.so` (copie du paquet),
3. `libopenxr_loader.so.1` puis `libopenxr_loader.so` (loader système).

### Mode debug

```sh
# activable sans recompiler
UNITY_OPENXR_SHIM_DEBUG=1 unity-editor ...
# ou à la compilation
cargo build --release --features debug
```

Chaque tentative de chargement, le runtime choisi et les échecs de frame sont
alors écrits sur **stderr**. Exemple réel :

```
[unity_openxr_shim] own library: Some(".../Runtime/linux/x64/libUnityOpenXR.so")
[unity_openxr_shim] loader candidates: [".../RuntimeLoaders/linux/x64/libopenxr_loader.so", "libopenxr_loader.so.1", "libopenxr_loader.so"]
[unity_openxr_shim]   rejected .../libopenxr_loader.so: libjsoncpp.so.26: cannot open shared object file
[unity_openxr_shim] loaded OpenXR loader: libopenxr_loader.so.1
```

> Note : la copie du loader livrée par Unity (Debian bullseye) réclame
> `libjsoncpp.so.26`. Sur une distribution plus récente (`libjsoncpp.so.27`),
> elle est rejetée et le loader système prend le relais — sans intervention.

## Architecture

Le shim est découpé pour être **testable sans casque, sans GPU, sans runtime** :

```
ffi.rs          traduit C ↔ Rust, ne contient aucune logique
  ├── shim.rs   machine à états Unity (session, frames, events)
  ├── live.rs   runtime OpenXR réel (Vulkan, swapchains)
  ├── layers.rs   pur état, testable : couches actives + registre de swapchains
  └── composition.rs   FFI des composition layers, branché sur layers.rs
        └── runtime.rs   trait OpenXrRuntime (le contrat)
              ├── mock.rs   implémentation déterministe (tests)
              └── live.rs   implémentation OpenXR réelle
```

Tout ce qui décide se trouve dans `shim.rs` et est couvert par 29 tests :
ordre du frame loop, poses stéréo, transitions d'état, propagation d'erreurs,
routage des événements, données de tracking.

## Tests

```sh
cargo test
# 87 passed; 0 failed (3 suites : unity_contract, stress, composition_ffi)
```

Les tests couvrent, comme OpenXR et Unity l'attendent :

- **session** : ordre `instance → system → session`, idempotence, transitions
  `Idle → Synchronized → Stopping`, destruction sûre sans session
- **rendu** : ordre strict `wait → begin → locate → end`, poses stéréo valides
  (œil gauche à -X), `predicted_display_time` monotone, `should_render` transmis
- **tracking** : casque distinct des manettes, manette gauche en -X, tracker FBT
  sans main, device inactif → pose identité (pas de données périmées)
- **événements** : un `NativeEvent` par état de session, événements d'extension
  (ex. dimming `1000796001`) routés vers `PollEventRouter` et non vers
  `ReceiveNativeEvent`
- **erreurs** : échec du graphics binding remonté lisiblement, échec mi-frame
  attribué à la bonne étape (`xrLocateViews`, ...)
- **stress** (`tests/stress.rs`) : 10 000 frames consécutives, 200 cycles
  session create/destroy, 5 000 événements d'un coup, 1 000 insertions de
  couches pseudo-aléatoires, 10 000 cycles swapchain create/release
- **composition layers** (`tests/composition_ffi.rs`) : appels FFI bruts avec
  callbacks `extern "C"`, pointeurs nuls, ids négatifs, tailles nulles,
  1 000 couches créées puis détruites, ordre arrière→avant vérifié

## Build

```sh
cargo build --release
# -> target/release/libUnityOpenXR.so
```

Dépendances : `libc`, `libgcc_s`. La `libopenxr_loader` est chargée
**à l'exécution** (`xr::Entry::load`) et n'est pas une dépendance de lien.

## Installation dans Unity

L'emplacement attendu dépend du loader activé. Pour Unity, le fichier doit être
placé là où `UnityOpenXR` est résolu par le `DllImport`, c'est-à-dire dans le
dossier des plugins de l'asset le plus prioritaire de la plateforme Linux x64.

La cible naturelle est le paquet `com.unity.xr.openxr` (fork AtelierVR), qui
n'expose aujourd'hui pour Linux que le *loader* OpenXR :

```
Packages/com.unity.xr.openxr/RuntimeLoaders/linux/x64/libopenxr_loader.so   # loader
Packages/com.unity.xr.openxr/RuntimeLoaders/linux/x64/libUnityOpenXR.so      # <- à ajouter
```

> Le `.meta` doit déclarer le plugin avec `Standalone: Linux64` activé et
> `CPU: x86_64`. Prendre modèle sur `RuntimeLoaders/linux/x64/libopenxr_loader.so.meta`.

## Stage 3 : Vulkan

Unity possède le `VkInstance`/`VkDevice`. Le shim les récupère par le mécanisme
standard des plugins natifs Unity :

```
Unity → UnityPluginLoad(IUnityInterfaces*)
         └─ GetInterface(IUnityGraphicsVulkanV2 GUID)
              └─ Instance() → UnityVulkanInstance { instance, physicalDevice, device, queueFamilyIndex }
                   └─ XrGraphicsBindingVulkanKHR → xrCreateSession
```

Si Unity n'a pas encore appelé `UnityPluginLoad`, `session_CreateSessionIfNeeded`
échoue avec un message explicite au lieu d'un `false` muet.

## Stage 4 : swapchains et projection

Une `XrSwapchain` est créée **par œil** (mono-image), au format
`VK_FORMAT_B8G8R8A8_SRGB` si le runtime l'accepte, sinon le premier format
annoncé. Chaque frame :

```
xrWaitFrame → xrBeginFrame → xrLocateViews
                               └─ enregistre pose/fov par œil
                               └─ crée les swapchains si absentes
xrAcquireSwapchainImage + xrWaitSwapchainImage (par œil)
xrEndFrame(CompositionLayerProjection{ swapchain images, poses, fov })
xrReleaseSwapchainImage
```

Si `should_render` est faux, `xrEndFrame` est envoyé **sans** layer : soumettre
des images périmées provoquerait un flicker.

### Multi-pass et single-pass instanced

Le mode vient de `NativeConfig_SetRenderMode` (réglage « Stereo Rendering Mode »
d'OpenXR) :

- **Multi-pass** : `Display_CreateTexture` est appelé deux fois, `RenderPass`
  publie deux passes de un `RenderParam` chacune, et les deux images sont
  copiées côte à côte dans la swapchain.
- **Single-pass instanced** : une seule **texture array** de deux slices est
  créée, et le descriptor publie **une** passe avec deux `RenderParam` qui ne
  diffèrent que par `textureArraySlice` (0 = gauche, 1 = droite). Publier deux
  passes pointant toutes deux sur la slice 0 fait rendre l'œil gauche pour les
  deux yeux. La copie Vulkan lit la slice de chaque œil
  (`VkImageSubresourceLayers.baseArrayLayer`).

### `deviceAnchorToEyePose` et projection

`deviceAnchorToEyePose` est relatif à la **pose de la caméra XR** (celle que le
subsystem input publie comme `XRNode.CenterEye`), pas au milieu des deux yeux :
Unity compose la pose de l'œil en `R(anchor) * t`, donc un autre ancrage décale
un œil de façon asymétrique.

La projection envoyée est **symétrique** (`m02 = m12 = 0`). Unity ajoute
lui-même le décalage hors-axe de chaque œil (`GetStereoProjectionMatrix` renvoie
`m02 = ±0.242`). Envoyer en plus les tangentes asymétriques d'OpenXR
(`(tanR + tanL) / tanW`) applique ce décalage deux fois, avec le **même signe**
pour les deux yeux : les yeux perdent leur convergence et l'œil droit apparaît
décalé (visible dans le miroir de `nox.mirror`). L'asymétrie angulaire réelle de
l'œil est portée par la rotation de `deviceAnchorToEyePose`.

Vérifié dans l'éditeur (Vulkan, SteamVR, 2204×2352/œil) : les deux moitiés de la
swapchain reçoivent une image distincte, et le miroir ne présente plus que la
parallaxe attendue (~11 px à 8 m).

## Ce qu'il reste pour une session réellement affichée (stage 6)

1. **Textures Unity ⇄ swapchain** : l'image acquise doit être celle dans
   laquelle Unity rend. Les composition layers attribuent déjà des `texture id`
   et connaissent la taille demandée, mais l'image Vulkan n'est pas encore
   importée dans Unity (`IUnityGraphicsVulkan::AccessTexture`).
2. `NativeConfig_GetProcAddressPtr` doit renvoyer une vraie
   `xrGetInstanceProcAddr` pour que la chaîne des features Unity fonctionne.

> ⚠️ **Aucun test n'a jamais atteint un runtime réel sur cette machine.**
> SteamVR refuse `xrCreateInstance` depuis le loader système, y compris en C
> brut sans notre bibliothèque. La valeur de ce code doit être validée sur
> Monado ou WiVRn (`XR_RUNTIME_JSON=/chemin/runtime.json`) avant de considérer
> le chemin de rendu comme fiable.

## Test manuel

```c
// Reproduit l'ordre de OpenXRLoaderBase
dlopen("./target/release/libUnityOpenXR.so", RTLD_NOW);
NativeConfig_SetApplicationInfo("app","1.0.0",0,"Unity");
session_RequestOpenXRApiVersion(1,0,0);
unity_ext_RequestEnableExtensionString("XR_KHR_vulkan_enable2");
session_InitializeSession();   // -> xrCreateInstance
session_GetSystem();           // -> xrGetSystem
```

Nécessite un runtime OpenXR actif (`/etc/xdg/openxr/1/active_runtime.json`) et,
pour SteamVR, un `vrserver` démarré.
