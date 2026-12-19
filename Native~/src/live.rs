//! Real OpenXR runtime, implementing [`OpenXrRuntime`] on top of `openxr`.
//!
//! Stage 3: a real Vulkan-bound session. Unity's `VkInstance`/`VkDevice` come
//! from [`crate::unity_vulkan`] (delivered through `UnityPluginLoad`), which is
//! what `xrCreateSession` requires on Linux x64.
//!
//! Everything decision-shaped lives in [`crate::shim`] and is covered by unit
//! tests; this module is the thin translation layer to a live runtime.

use openxr as xr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::runtime::{
    FrameState, Handle, OpenXrRuntime, Pose, RuntimeEvent, SessionState, ViewState, XrStatus,
};
use xr::sys::Handle as _;

use crate::render_source;
use crate::texture_handoff::ImageHandoff;
use crate::unity_vulkan;

/// Turn an OpenXR `sys::Result` into our own status.
fn sys_to_status(r: xr::sys::Result) -> Result<(), XrStatus> {
    if r == xr::sys::Result::SUCCESS {
        Ok(())
    } else {
        Err(map_err(r))
    }
}

fn map_err(e: xr::sys::Result) -> XrStatus {
    use xr::sys::Result as R;
    match e {
        R::SUCCESS => XrStatus::Success,
        R::ERROR_FUNCTION_UNSUPPORTED => XrStatus::FunctionUnsupported,
        R::ERROR_CALL_ORDER_INVALID => XrStatus::CallOrderInvalid,
        R::SESSION_LOSS_PENDING => XrStatus::SessionLossPending,
        R::ERROR_SESSION_NOT_RUNNING => XrStatus::SessionNotFocused,
        other => XrStatus::Other(other.into_raw()),
    }
}

fn conv_state(s: xr::SessionState) -> SessionState {
    match s {
        xr::SessionState::IDLE => SessionState::Idle,
        xr::SessionState::READY => SessionState::Ready,
        xr::SessionState::SYNCHRONIZED => SessionState::Synchronized,
        xr::SessionState::VISIBLE => SessionState::Visible,
        xr::SessionState::FOCUSED => SessionState::Focused,
        xr::SessionState::STOPPING => SessionState::Stopping,
        xr::SessionState::EXITING => SessionState::Exiting,
        xr::SessionState::LOSS_PENDING => SessionState::LossPending,
        _ => SessionState::Unknown,
    }
}

/// A session plus the frame plumbing `openxr` splits out.
struct LiveSession {
    session: xr::Session<xr::Vulkan>,
    waiter: xr::FrameWaiter,
    stream: xr::FrameStream<xr::Vulkan>,
    /// Kept for swapchain (re)creation, which needs the system id.
    #[allow(dead_code)]
    system: xr::SystemId,
    /// App-space reference space used for poses / tracking.
    app_space: xr::Space,
    frame: Option<xr::FrameState>,
    /// Colour swapchain both eyes share (stereo is done via sub-rects).
    swapchain: Option<xr::Swapchain<xr::Vulkan>>,
    /// Image index currently acquired, if any.
    acquired: Option<u32>,
    /// Size the swapchain was created with, so a change recreates it.
    extent: Option<(u32, u32)>,
    /// Format the swapchain was created with.
    format: Option<<xr::Vulkan as xr::Graphics>::Format>,
    /// Raw views located this frame, reused by the projection layer.
    raw_views: Vec<xr::View>,
    /// Swapchain images exposed to Unity (stage 7).
    handoff: ImageHandoff,
    /// Recommended per-eye render size (single eye), from the runtime.
    recommended: (u32, u32),
    /// Hand tracking actions, created once the session exists.
    actions: Option<HandActions>,
    /// OpenXR hand trackers, created on first use by Unity's XR Hands
    /// provider. `None` until asked for; a `None` slot means the runtime
    /// refused that hand.
    hand_trackers: Option<[Option<xr::HandTracker>; 2]>,
}

/// Action graph used to track the two controllers.
///
/// Unity exposes controllers through its XR input provider, so the shim needs
/// real poses and button values from OpenXR. A single action set with `grip`
/// poses plus the two most common buttons is enough to populate
/// `UnityEngine.XR.InputDevices` with something usable.
struct HandActions {
    set: xr::ActionSet,
    /// Kept alive so the action spaces stay valid; poses are read from the
    /// spaces, not from the actions.
    poses: [xr::Action<xr::Posef>; 2],
    trigger: [xr::Action<f32>; 2],
    trigger_click: [xr::Action<bool>; 2],
    squeeze: [xr::Action<f32>; 2],
    squeeze_click: [xr::Action<bool>; 2],
    thumbstick: [xr::Action<xr::Vector2f>; 2],
    thumbstick_click: [xr::Action<bool>; 2],
    thumbstick_touch: [xr::Action<bool>; 2],
    primary: [xr::Action<bool>; 2],
    primary_touch: [xr::Action<bool>; 2],
    secondary: [xr::Action<bool>; 2],
    secondary_touch: [xr::Action<bool>; 2],
    thumbrest_touch: [xr::Action<bool>; 2],
    menu: [xr::Action<bool>; 2],
    paths: [xr::Path; 2],
    spaces: [Option<xr::Space>; 2],
}

// ---------------------------------------------------------------------------
// Frame-stage watchdog
// ---------------------------------------------------------------------------
//
// A stutter is either "the compositor held us" (`xrWaitFrame`/acquire blocking)
// or "we held ourselves" (blit + `xrEndFrame`). Both are invisible in a log
// that only writes when something fails, so instead of polling or sampling
// every frame we time each stage and log *only* the ones that overrun. A
// healthy session writes nothing; a stuttering one names the culprit and the
// delay, which is the difference between fixing it and guessing.

/// A stage slower than this is worth a line.
const SLOW_STAGE_MS: f64 = 20.0;

/// Frame counter shared by the watchdog, so a slow line can be tied to a frame.
static FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Log a stage that overran, at most once every 200 ms per stage.
fn note_stage_time(stage: &'static str, elapsed: std::time::Duration) {
    let ms = elapsed.as_secs_f64() * 1000.0;
    if ms < SLOW_STAGE_MS {
        return;
    }

    // Same reasoning as `crashlog::mark`: a wedged frame must not turn into a
    // log flood, and a mutex is fine here because we only reach this on the
    // slow path.
    static LAST: std::sync::Mutex<[u64; 3]> = std::sync::Mutex::new([0; 3]);
    let slot = match stage {
        "xrWaitFrame" => 0,
        "xrEndFrame" => 1,
        _ => 2,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if now.saturating_sub(last[slot]) < 200 {
            return;
        }
        last[slot] = now;
    }

    log::warn!(
        "[openxr-shim] slow {stage}: {ms:.1} ms (frame #{})",
        FRAMES.load(Ordering::Relaxed)
    );
}

/// Times one stage of the frame loop and logs it if it overruns, including on
/// early return (`Drop` runs on every path, `?` included).
struct StageGuard {
    stage: &'static str,
    started: std::time::Instant,
}

impl StageGuard {
    fn new(stage: &'static str) -> Self {
        Self {
            stage,
            started: std::time::Instant::now(),
        }
    }
}

impl Drop for StageGuard {
    fn drop(&mut self) {
        note_stage_time(self.stage, self.started.elapsed());
    }
}

/// Count `xrEndFrame` calls per outcome.
///
/// A black headset with a healthy Unity means we are either not submitting a
/// layer (`should_render` false, no image, no blit source) or the content is
/// black; this tells which one without guessing.
fn note_present(branch: &'static str) {
    static COUNTS: std::sync::Mutex<(u64, [u32; 4])> = std::sync::Mutex::new((0, [0; 4]));
    let mut guard = COUNTS.lock().unwrap_or_else(|e| e.into_inner());
    let (total, per) = &mut *guard;
    let slot = match branch {
        "content" => 0,
        "empty: should_render=false" => 1,
        "empty: no acquired image" => 2,
        _ => 3,
    };
    per[slot] += 1;
    *total += 1;
    if *total <= 3 || total.is_multiple_of(600) {
        log::info!(
            "[openxr-shim] end_frame #{}: {branch} (content={} no-render={} no-image={} no-source={})",
            *total,
            per[0],
            per[1],
            per[2],
            per[3]
        );
    }
}

impl HandActions {
    /// Build the action set, suggest bindings and attach it to the session.
    fn create(instance: &xr::Instance, session: &xr::Session<xr::Vulkan>) -> Option<Self> {
        let left_path = instance.string_to_path("/user/hand/left").ok()?;
        let right_path = instance.string_to_path("/user/hand/right").ok()?;

        let set = match instance.create_action_set("unity_shim_input", "Unity OpenXR shim", 0) {
            Ok(set) => set,
            Err(e) => {
                log::warn!("[openxr-shim] create_action_set failed: {e}");
                return None;
            }
        };

        let subactions = [left_path, right_path];
        macro_rules! action {
            ($ty:ty, $name:expr, $label:expr) => {
                match set.create_action::<$ty>($name, $label, &subactions) {
                    Ok(action) => action,
                    Err(e) => {
                        log::warn!("[openxr-shim] create_action {}: {e}", $name);
                        return None;
                    }
                }
            };
        }
        macro_rules! pair {
            ($ty:ty, $name:literal, $label:literal) => {{
                [
                    action!($ty, concat!("left_", $name), concat!("Left ", $label)),
                    action!($ty, concat!("right_", $name), concat!("Right ", $label)),
                ]
            }};
        }

        let poses = pair!(xr::Posef, "grip_pose", "Grip pose");
        let trigger = pair!(f32, "trigger", "Trigger");
        let trigger_click = pair!(bool, "trigger_click", "Trigger click");
        let squeeze = pair!(f32, "squeeze", "Squeeze");
        let squeeze_click = pair!(bool, "squeeze_click", "Squeeze click");
        let thumbstick = pair!(xr::Vector2f, "thumbstick", "Thumbstick");
        let thumbstick_click = pair!(bool, "thumbstick_click", "Thumbstick click");
        let thumbstick_touch = pair!(bool, "thumbstick_touch", "Thumbstick touch");
        let primary = pair!(bool, "primary", "Primary");
        let primary_touch = pair!(bool, "primary_touch", "Primary touch");
        let secondary = pair!(bool, "secondary", "Secondary");
        let secondary_touch = pair!(bool, "secondary_touch", "Secondary touch");
        let thumbrest_touch = pair!(bool, "thumbrest_touch", "Thumbrest touch");
        let menu = pair!(bool, "menu", "Menu");

        // A single invalid path rejects the whole suggestion, so each profile
        // gets only paths it supports. The complete list is submitted once per
        // profile: runtimes replace a profile's previous suggestion on repeat
        // calls, which otherwise leaves only the last button binding and no
        // grip pose (SteamVR's generated binding file showed `poses: []`).
        macro_rules! binding_list {
            ($($path:expr => $action:expr),* $(,)?) => {{
                let mut list = Vec::new();
                $(
                    match instance.string_to_path($path) {
                        Ok(path) => list.push(xr::Binding::new($action, path)),
                        Err(e) => log::warn!("[openxr-shim] input path {}: {e}", $path),
                    };
                )*
                list
            }};
        }

        for profile in [
            "/interaction_profiles/khr/simple_controller",
            "/interaction_profiles/oculus/touch_controller",
            "/interaction_profiles/valve/index_controller",
            "/interaction_profiles/htc/vive_controller",
            "/interaction_profiles/htc/vive_tracker_handed",
            "/interaction_profiles/microsoft/mixed_reality_controller",
        ] {
            let Ok(path) = instance.string_to_path(profile) else {
                continue;
            };
            let bindings = match profile {
                "/interaction_profiles/khr/simple_controller" => binding_list![
                    "/user/hand/left/input/grip/pose" => &poses[0],
                    "/user/hand/right/input/grip/pose" => &poses[1],
                    "/user/hand/left/input/select/click" => &primary[0],
                    "/user/hand/right/input/select/click" => &primary[1],
                    "/user/hand/left/input/menu/click" => &menu[0],
                    "/user/hand/right/input/menu/click" => &menu[1],
                ],
                "/interaction_profiles/oculus/touch_controller" => binding_list![
                    "/user/hand/left/input/grip/pose" => &poses[0],
                    "/user/hand/right/input/grip/pose" => &poses[1],
                    "/user/hand/left/input/trigger/value" => &trigger[0],
                    "/user/hand/right/input/trigger/value" => &trigger[1],
                    "/user/hand/left/input/squeeze/value" => &squeeze[0],
                    "/user/hand/right/input/squeeze/value" => &squeeze[1],
                    "/user/hand/left/input/thumbstick" => &thumbstick[0],
                    "/user/hand/right/input/thumbstick" => &thumbstick[1],
                    "/user/hand/left/input/thumbstick/click" => &thumbstick_click[0],
                    "/user/hand/right/input/thumbstick/click" => &thumbstick_click[1],
                    "/user/hand/left/input/thumbstick/touch" => &thumbstick_touch[0],
                    "/user/hand/right/input/thumbstick/touch" => &thumbstick_touch[1],
                    "/user/hand/left/input/x/click" => &primary[0],
                    "/user/hand/left/input/x/touch" => &primary_touch[0],
                    "/user/hand/left/input/y/click" => &secondary[0],
                    "/user/hand/left/input/y/touch" => &secondary_touch[0],
                    "/user/hand/right/input/a/click" => &primary[1],
                    "/user/hand/right/input/a/touch" => &primary_touch[1],
                    "/user/hand/right/input/b/click" => &secondary[1],
                    "/user/hand/right/input/b/touch" => &secondary_touch[1],
                    "/user/hand/left/input/thumbrest/touch" => &thumbrest_touch[0],
                    "/user/hand/right/input/thumbrest/touch" => &thumbrest_touch[1],
                    "/user/hand/left/input/menu/click" => &menu[0],
                ],
                "/interaction_profiles/valve/index_controller" => binding_list![
                    "/user/hand/left/input/grip/pose" => &poses[0],
                    "/user/hand/right/input/grip/pose" => &poses[1],
                    "/user/hand/left/input/trigger/value" => &trigger[0],
                    "/user/hand/right/input/trigger/value" => &trigger[1],
                    "/user/hand/left/input/trigger/click" => &trigger_click[0],
                    "/user/hand/right/input/trigger/click" => &trigger_click[1],
                    "/user/hand/left/input/squeeze/value" => &squeeze[0],
                    "/user/hand/right/input/squeeze/value" => &squeeze[1],
                    "/user/hand/left/input/thumbstick" => &thumbstick[0],
                    "/user/hand/right/input/thumbstick" => &thumbstick[1],
                    "/user/hand/left/input/thumbstick/click" => &thumbstick_click[0],
                    "/user/hand/right/input/thumbstick/click" => &thumbstick_click[1],
                    "/user/hand/left/input/thumbstick/touch" => &thumbstick_touch[0],
                    "/user/hand/right/input/thumbstick/touch" => &thumbstick_touch[1],
                    "/user/hand/left/input/a/click" => &primary[0],
                    "/user/hand/left/input/a/touch" => &primary_touch[0],
                    "/user/hand/left/input/b/click" => &secondary[0],
                    "/user/hand/left/input/b/touch" => &secondary_touch[0],
                    "/user/hand/right/input/a/click" => &primary[1],
                    "/user/hand/right/input/a/touch" => &primary_touch[1],
                    "/user/hand/right/input/b/click" => &secondary[1],
                    "/user/hand/right/input/b/touch" => &secondary_touch[1],
                ],
                "/interaction_profiles/htc/vive_tracker_handed" => binding_list![
                    "/user/hand/left/input/grip/pose" => &poses[0],
                    "/user/hand/right/input/grip/pose" => &poses[1],
                ],
                "/interaction_profiles/htc/vive_controller" => binding_list![
                    "/user/hand/left/input/grip/pose" => &poses[0],
                    "/user/hand/right/input/grip/pose" => &poses[1],
                    "/user/hand/left/input/trigger/value" => &trigger[0],
                    "/user/hand/right/input/trigger/value" => &trigger[1],
                    "/user/hand/left/input/trigger/click" => &trigger_click[0],
                    "/user/hand/right/input/trigger/click" => &trigger_click[1],
                    "/user/hand/left/input/squeeze/click" => &squeeze_click[0],
                    "/user/hand/right/input/squeeze/click" => &squeeze_click[1],
                    "/user/hand/left/input/trackpad" => &thumbstick[0],
                    "/user/hand/right/input/trackpad" => &thumbstick[1],
                    "/user/hand/left/input/trackpad/click" => &thumbstick_click[0],
                    "/user/hand/right/input/trackpad/click" => &thumbstick_click[1],
                    "/user/hand/left/input/trackpad/touch" => &thumbstick_touch[0],
                    "/user/hand/right/input/trackpad/touch" => &thumbstick_touch[1],
                    "/user/hand/left/input/menu/click" => &menu[0],
                    "/user/hand/right/input/menu/click" => &menu[1],
                ],
                _ => binding_list![
                    "/user/hand/left/input/grip/pose" => &poses[0],
                    "/user/hand/right/input/grip/pose" => &poses[1],
                    "/user/hand/left/input/trigger/value" => &trigger[0],
                    "/user/hand/right/input/trigger/value" => &trigger[1],
                    "/user/hand/left/input/trigger/click" => &trigger_click[0],
                    "/user/hand/right/input/trigger/click" => &trigger_click[1],
                    "/user/hand/left/input/squeeze/click" => &squeeze_click[0],
                    "/user/hand/right/input/squeeze/click" => &squeeze_click[1],
                    "/user/hand/left/input/thumbstick" => &thumbstick[0],
                    "/user/hand/right/input/thumbstick" => &thumbstick[1],
                    "/user/hand/left/input/thumbstick/click" => &thumbstick_click[0],
                    "/user/hand/right/input/thumbstick/click" => &thumbstick_click[1],
                    "/user/hand/left/input/thumbstick/touch" => &thumbstick_touch[0],
                    "/user/hand/right/input/thumbstick/touch" => &thumbstick_touch[1],
                    "/user/hand/left/input/x/click" => &primary[0],
                    "/user/hand/left/input/x/touch" => &primary_touch[0],
                    "/user/hand/left/input/y/click" => &secondary[0],
                    "/user/hand/left/input/y/touch" => &secondary_touch[0],
                    "/user/hand/right/input/a/click" => &primary[1],
                    "/user/hand/right/input/a/touch" => &primary_touch[1],
                    "/user/hand/right/input/b/click" => &secondary[1],
                    "/user/hand/right/input/b/touch" => &secondary_touch[1],
                    "/user/hand/left/input/menu/click" => &menu[0],
                ],
            };
            match instance.suggest_interaction_profile_bindings(path, &bindings) {
                Ok(()) => log::info!("[openxr-shim] bindings accepted for {profile}"),
                Err(e) => log::warn!("[openxr-shim] {profile} rejected its bindings: {e}"),
            }
        }

        if let Err(e) = session.attach_action_sets(&[&set]) {
            log::warn!("[openxr-shim] attach_action_sets failed: {e}");
            return None;
        }
        log::info!("[openxr-shim] input action set attached");

        let spaces = [
            poses[0]
                .create_space(session, left_path, xr::Posef::IDENTITY)
                .map_err(|e| log::warn!("[openxr-shim] left action space: {e}"))
                .ok(),
            poses[1]
                .create_space(session, right_path, xr::Posef::IDENTITY)
                .map_err(|e| log::warn!("[openxr-shim] right action space: {e}"))
                .ok(),
        ];

        Some(HandActions {
            set,
            poses,
            trigger,
            trigger_click,
            squeeze,
            squeeze_click,
            thumbstick,
            thumbstick_click,
            thumbstick_touch,
            primary,
            primary_touch,
            secondary,
            secondary_touch,
            thumbrest_touch,
            menu,
            paths: [left_path, right_path],
            spaces,
        })
    }

    /// Sync actions and refresh the published snapshot.
    fn update(
        &self,
        session: &xr::Session<xr::Vulkan>,
        app_space: &xr::Space,
        time: xr::Time,
        instance: Option<&xr::Instance>,
    ) {
        if let Err(e) = session.sync_actions(&[xr::ActiveActionSet::new(&self.set)]) {
            log::warn!("[openxr-shim] sync_actions failed: {e}");
            return;
        }

        let mut snapshot = crate::input_state::get();

        // `Action<Posef>` is not `ActionInput` in this crate: a pose is read by
        // locating the action's space, not by querying an action state.
        let read_pose = |space: Option<&xr::Space>| {
            space.and_then(|space| {
                space.locate(app_space, time).ok().filter(|l| {
                    l.location_flags.contains(
                        xr::SpaceLocationFlags::POSITION_VALID
                            | xr::SpaceLocationFlags::ORIENTATION_VALID,
                    )
                })
            })
        };

        let mut hand_states = [crate::input_state::HandState::default(); 2];
        let mut located = [false; 2];

        for (index, path) in self.paths.iter().enumerate() {
            let path = *path;
            let pose = read_pose(self.spaces[index].as_ref());
            let tracked = pose.is_some();
            located[index] = tracked;

            let trigger = read_f32(&self.trigger[index], session, path);
            let squeeze = read_f32(&self.squeeze[index], session, path);
            let joystick = read_vec2(&self.thumbstick[index], session, path);
            let trigger_click = read_bool(&self.trigger_click[index], session, path);
            let squeeze_click = read_bool(&self.squeeze_click[index], session, path);
            let joystick_touch = read_bool(&self.thumbstick_touch[index], session, path);
            let thumbrest_touch = read_bool(&self.thumbrest_touch[index], session, path);

            hand_states[index] = crate::input_state::HandState {
                tracked,
                position: pose.map_or([0.0; 3], |l| {
                    [l.pose.position.x, l.pose.position.y, l.pose.position.z]
                }),
                rotation: pose.map_or([0.0, 0.0, 0.0, 1.0], |l| {
                    [
                        l.pose.orientation.x,
                        l.pose.orientation.y,
                        l.pose.orientation.z,
                        l.pose.orientation.w,
                    ]
                }),
                trigger,
                trigger_button: trigger_click || trigger > 0.5,
                grip: squeeze,
                grip_button: squeeze_click || squeeze > 0.5,
                primary: read_bool(&self.primary[index], session, path),
                primary_touch: read_bool(&self.primary_touch[index], session, path),
                secondary: read_bool(&self.secondary[index], session, path),
                secondary_touch: read_bool(&self.secondary_touch[index], session, path),
                joystick,
                joystick_click: read_bool(&self.thumbstick_click[index], session, path),
                joystick_touch,
                secondary_joystick: [0.0; 2],
                secondary_joystick_click: false,
                secondary_joystick_touch: false,
                thumbrest: thumbrest_touch || joystick_touch,
                menu: read_bool(&self.menu[index], session, path),
                user_presence: true,
                connected: true,
            };
        }

        snapshot.left = hand_states[0];
        snapshot.right = hand_states[1];
        note_input_activity(self, session, instance);

        // Why is a hand not tracked? Either the runtime has no active input for
        // that subaction path, or the space locates without valid flags. Log the
        // real reason instead of guessing.
        if !located[0] || !located[1] {
            use std::sync::atomic::AtomicU32;
            static WARNED: AtomicU32 = AtomicU32::new(0);
            let n = WARNED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 4 || n.is_multiple_of(600) {
                for (index, side) in ["left", "right"].iter().enumerate() {
                    match &self.spaces[index] {
                        None => log::warn!("[openxr-shim] {side}: no grip action space"),
                        Some(space) => match space.locate(app_space, time) {
                            Ok(l) => log::info!(
                                "[openxr-shim] {side}: grip located flags={:?}",
                                l.location_flags
                            ),
                            Err(e) => log::warn!("[openxr-shim] {side}: grip locate failed: {e}"),
                        },
                    }
                }
            }
        }

        crate::input_state::publish(snapshot);
    }
}

fn read_bool(action: &xr::Action<bool>, session: &xr::Session<xr::Vulkan>, path: xr::Path) -> bool {
    action
        .state(session, path)
        .map(|s| s.current_state)
        .unwrap_or(false)
}

/// Every few seconds, report what the runtime returns for each hand.
///
/// `active` is the interesting half: a hand whose actions are never active has
/// no bound input source for that subaction path (runtime role problem), while
/// an active action with a zero value simply is not pressed.
fn note_input_activity(
    actions: &HandActions,
    session: &xr::Session<xr::Vulkan>,
    instance: Option<&xr::Instance>,
) {
    static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if !CALLS.fetch_add(1, Ordering::Relaxed).is_multiple_of(300) {
        return;
    }

    let mut line = String::from("[openxr-shim] input");
    for (index, side) in ["left", "right"].iter().enumerate() {
        let path = actions.paths[index];
        let trigger = actions.trigger[index].state(session, path).ok();
        let squeeze = actions.squeeze[index].state(session, path).ok();
        let stick = actions.thumbstick[index].state(session, path).ok();
        let primary = actions.primary[index].state(session, path).ok();
        let secondary = actions.secondary[index].state(session, path).ok();
        let menu = actions.menu[index].state(session, path).ok();
        let flag = |active: Option<bool>| if active.unwrap_or(false) { "*" } else { "" };
        line.push_str(&format!(
            "\n  {side}: trigger={:.2}{} squeeze={:.2}{} stick=({:.2},{:.2}){} primary={}{} secondary={}{} menu={}{} active(trigger={} squeeze={} stick={} primary={} secondary={})",
            trigger.as_ref().map(|s| s.current_state).unwrap_or(0.0),
            flag(trigger.as_ref().map(|s| s.is_active)),
            squeeze.as_ref().map(|s| s.current_state).unwrap_or(0.0),
            flag(squeeze.as_ref().map(|s| s.is_active)),
            stick.as_ref().map(|s| s.current_state.x).unwrap_or(0.0),
            stick.as_ref().map(|s| s.current_state.y).unwrap_or(0.0),
            flag(stick.as_ref().map(|s| s.is_active)),
            primary.as_ref().map(|s| s.current_state).unwrap_or(false),
            flag(primary.as_ref().map(|s| s.is_active)),
            secondary.as_ref().map(|s| s.current_state).unwrap_or(false),
            flag(secondary.as_ref().map(|s| s.is_active)),
            menu.as_ref().map(|s| s.current_state).unwrap_or(false),
            flag(menu.as_ref().map(|s| s.is_active)),
            trigger.as_ref().map(|s| s.is_active).unwrap_or(false),
            squeeze.as_ref().map(|s| s.is_active).unwrap_or(false),
            stick.as_ref().map(|s| s.is_active).unwrap_or(false),
            primary.as_ref().map(|s| s.is_active).unwrap_or(false),
            secondary.as_ref().map(|s| s.is_active).unwrap_or(false),
        ));
    }

    // Which interaction profile the runtime bound the hand to: a device with no
    // profile of its own (a tracker taking the hand role, an unknown controller)
    // leaves every action inactive above.
    if let Some(instance) = instance {
        let mut profiles = String::new();
        for (index, side) in ["left", "right"].iter().enumerate() {
            let text = interaction_profile(instance, session, actions.paths[index])
                .unwrap_or_else(|| "<none>".to_owned());
            profiles.push_str(&format!(" {side}={text}"));
        }
        line.push_str(&format!("\n  profiles:{profiles}"));
    }

    log::info!("{line}");
}

fn read_f32(action: &xr::Action<f32>, session: &xr::Session<xr::Vulkan>, path: xr::Path) -> f32 {
    action
        .state(session, path)
        .map(|s| s.current_state)
        .unwrap_or(0.0)
}

fn read_vec2(
    action: &xr::Action<xr::Vector2f>,
    session: &xr::Session<xr::Vulkan>,
    path: xr::Path,
) -> [f32; 2] {
    action
        .state(session, path)
        .map(|s| [s.current_state.x, s.current_state.y])
        .unwrap_or([0.0; 2])
}

impl LiveSession {
    /// Full stereo swapchain size: both eyes side by side.
    fn stereo_extent(&self) -> (u32, u32) {
        let (w, h) = self.recommended;
        (w.saturating_mul(2), h)
    }
}

/// `VK_FORMAT_B8G8R8A8_SRGB`, the format Unity renders VR into.
const DEFAULT_FORMAT: <xr::Vulkan as xr::Graphics>::Format = 44;

/// Swapchain format requested by the display bridge (Unity's eye-texture
/// `VkFormat`). Chosen so `vkCmdBlitImage` can copy without conversion.
static PREFERRED_FORMAT: Mutex<Option<<xr::Vulkan as xr::Graphics>::Format>> = Mutex::new(None);

/// Ask the next swapchain creation to use Unity's texture format when the
/// runtime supports it.
pub fn set_swapchain_format(format: i32) {
    if format > 0 {
        *PREFERRED_FORMAT.lock().unwrap_or_else(|e| e.into_inner()) = Some(format as u32);
    }
}

fn preferred_format() -> Option<<xr::Vulkan as xr::Graphics>::Format> {
    *PREFERRED_FORMAT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Fallback render size when the runtime offers no recommended image rect.
const DEFAULT_EXTENT: (u32, u32) = (2048, 2048);

/// Sub-rect of the shared stereo image that belongs to `eye`.
///
/// Two eyes split the image horizontally; a single view uses all of it. Kept as
/// a pure function so the pixel maths is testable without a runtime.
fn eye_sub_rect(eye: usize, eye_count: usize, width: u32, height: u32) -> xr::Rect2Di {
    if eye_count <= 1 {
        return xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: width as i32,
                height: height as i32,
            },
        };
    }

    let half = (width / 2) as i32;
    xr::Rect2Di {
        offset: xr::Offset2Di {
            x: (eye as i32) * half,
            y: 0,
        },
        extent: xr::Extent2Di {
            width: half,
            height: height as i32,
        },
    }
}

impl LiveSession {
    /// Create (or recreate) the stereo swapchain at `extent`.
    fn ensure_swapchain(&mut self, extent: (u32, u32)) -> Result<(), XrStatus> {
        // Pick the format the runtime supports that matches Unity's eye
        // texture, so the blit is a same-format copy (`vkCmdBlitImage` cannot
        // convert between UNORM and SRGB variants).
        let formats = self
            .session
            .enumerate_swapchain_formats()
            .map_err(map_err)?;
        let format = match preferred_format() {
            Some(p) if formats.contains(&p) => p,
            _ if formats.contains(&DEFAULT_FORMAT) => DEFAULT_FORMAT,
            _ => *formats.first().ok_or(XrStatus::FunctionUnsupported)?,
        };

        if self.extent == Some(extent) && self.format == Some(format) && self.swapchain.is_some() {
            return Ok(());
        }

        // Releasing before rebuilding avoids holding two chains at once.
        self.release_image();
        self.swapchain = None;

        let (width, height) = extent;

        let info = xr::SwapchainCreateInfo {
            create_flags: xr::SwapchainCreateFlags::EMPTY,
            usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT
                | xr::SwapchainUsageFlags::SAMPLED
                // Required to copy Unity's eye texture into the swapchain image.
                // Without it the runtime does not create the image with
                // VK_IMAGE_USAGE_TRANSFER_DST_BIT, `vkCmdCopyImage` into it is
                // invalid, and because that command returns `void` nothing ever
                // reports the failure: the headset stays black while every call
                // above it succeeds.
                | xr::SwapchainUsageFlags::TRANSFER_DST,
            format,
            sample_count: 1,
            width,
            height,
            face_count: 1,
            array_size: 1,
            mip_count: 1,
        };

        let chain = self.session.create_swapchain(&info).map_err(map_err)?;

        // Stage 7: publish the raw VkImage handles so the graphics thread can
        // blit them into Unity's render texture.
        let images: Vec<u64> = chain.enumerate_images().map_err(map_err)?;
        // A chain with zero images would leave `acquire_image` returning an
        // index the blit path cannot map, so treat it as a hard failure and
        // keep the previous extent so the next frame retries.
        if images.is_empty() {
            log::error!("[openxr-shim] swapchain {width}x{height}: runtime exposed 0 images");
            return Err(XrStatus::FunctionUnsupported);
        }
        let swapchain_handle = chain.as_raw().into_raw();
        let changed = self
            .handoff
            .set_images(images, extent, format as i32, swapchain_handle);
        if changed {
            crate::shim_debug!(
                "swapchain {width}x{height} format {format}, {} image(s) exposed",
                self.handoff.image_count()
            );
        }

        self.swapchain = Some(chain);
        self.extent = Some(extent);
        self.format = Some(format);
        log::info!("[openxr-shim] swapchain recreated {width}x{height} format {format}");
        Ok(())
    }

    /// Acquire + wait one image for this frame.
    fn acquire_image(&mut self, frame: &xr::FrameState) -> Result<u32, XrStatus> {
        let chain = self.swapchain.as_mut().ok_or(XrStatus::CallOrderInvalid)?;
        let _ = frame;
        crate::crashlog::mark("xrAcquireSwapchainImage: enter");
        let image = match chain.acquire_image() {
            Ok(image) => image,
            Err(e) => {
                // Never silent: a failing acquire is the app's frame being
                // dropped, and it used to show up only as a stutter.
                log::warn!("[openxr-shim] xrAcquireSwapchainImage failed: {e}");
                return Err(map_err(e));
            }
        };
        crate::crashlog::mark("xrAcquireSwapchainImage: returned");
        crate::crashlog::mark("xrWaitSwapchainImage: enter");
        match chain.wait_image(xr::Duration::from_nanos(100_000_000)) {
            Ok(()) => {}
            Err(e) => {
                // 100 ms is several display periods: a timeout means the
                // compositor still holds the image, so this frame cannot be
                // presented. Returning the error lets the caller skip the
                // frame instead of blitting into an image OpenXR locked.
                log::warn!("[openxr-shim] xrWaitSwapchainImage failed: {e}");
                return Err(map_err(e));
            }
        };
        crate::crashlog::mark("xrWaitSwapchainImage: returned");
        self.acquired = Some(image);
        Ok(image)
    }

    /// Release the acquired image, if any.
    fn release_image(&mut self) {
        if self.acquired.take().is_some() {
            if let Some(chain) = self.swapchain.as_mut() {
                crate::crashlog::mark("xrReleaseSwapchainImage: enter");
                let _ = chain.release_image();
                crate::crashlog::mark("xrReleaseSwapchainImage: returned");
            }
        }
    }

    /// Per-eye projection views built from the views located this frame.
    fn views_for_projection(&self) -> Vec<ProjectionViewData> {
        let (width, height) = self.extent.unwrap_or((0, 0));
        let eye_count = self.raw_views.len();
        self.raw_views
            .iter()
            .enumerate()
            .map(|(eye, v)| ProjectionViewData {
                pose: v.pose,
                fov: v.fov,
                sub_rect: eye_sub_rect(eye, eye_count, width, height),
            })
            .collect()
    }
}

/// Pose/FOV/sub-rect for one eye when building a projection layer.
struct ProjectionViewData {
    pose: xr::Posef,
    fov: xr::Fovf,
    sub_rect: xr::Rect2Di,
}

pub struct LiveRuntime {
    entry: xr::Entry,
    instance: Option<xr::Instance>,
    system: Option<xr::SystemId>,
    session: Option<LiveSession>,
    event_buf: xr::EventDataBuffer,
}

// Handles are only used from Unity's thread; the Mutex serialises access.
unsafe impl Send for LiveRuntime {}

static LIVE: Mutex<Option<LiveRuntime>> = Mutex::new(None);
static RUNTIME_NAME: Mutex<String> = Mutex::new(String::new());
/// One-shot log for the first successful presentation (diagnostics).
static PRESENT_LOGGED: AtomicBool = AtomicBool::new(false);

/// Run `f` with the live runtime, opening it on first use.
pub fn with_live<R>(f: impl FnOnce(&mut LiveRuntime) -> R, default: R) -> R {
    let mut guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        match LiveRuntime::open() {
            Some(rt) => *guard = Some(rt),
            None => return default,
        }
    }
    match guard.as_mut() {
        Some(rt) => f(rt),
        None => default,
    }
}

/// Open the OpenXR loader, searching the paths Unity actually ships it to.
///
/// `openxr::Entry::load` relies on the dynamic linker's search path, which does
/// not include `RuntimeLoaders/linux/x64` where Unity keeps its copy (Unity
/// `dlopen`s that file by absolute path, so it never enters the namespace).
/// We therefore try the explicit list from [`crate::loader::candidates`] first.
fn load_entry() -> Result<xr::Entry, String> {
    let own = crate::loader::own_library_path();
    let env = std::env::var("XR_LOADER_PATH").ok();
    let candidates = crate::loader::candidates(own.as_deref(), env.as_deref());
    crate::shim_debug!("own library: {own:?}");
    crate::shim_debug!("loader candidates: {candidates:?}");

    for path in &candidates {
        // SAFETY: dlopen/dlsym on a loader path supplied by the user or found
        // on disk; the resulting Entry carries the library for its lifetime.
        match unsafe { try_load_loader(path) } {
            Ok(entry) => {
                crate::shim_debug!("loaded OpenXR loader: {path}");
                return Ok(entry);
            }
            Err(e) => crate::shim_debug!("  rejected {path}: {e}"),
        }
    }

    Err(crate::loader::diagnostics())
}

/// Load one candidate and adopt it as the OpenXR entry.
///
/// # Safety
/// `path` must name a valid OpenXR loader shared object when it is an absolute
/// path; bare sonames are handed to the dynamic linker.
unsafe fn try_load_loader(path: &str) -> Result<xr::Entry, String> {
    // A bare soname: let the dynamic linker resolve it as usual.
    if !path.contains('/') {
        return xr::Entry::load(&()).map_err(|e| e.to_string());
    }

    // A concrete file. `openxr` has no "load from this handle" entry point, so
    // we `dlopen` it ourselves and resolve `xrGetInstanceProcAddr`, which is all
    // the loader needs to expose.
    let lib = libloading::Library::new(path).map_err(|e| e.to_string())?;
    let gipa: libloading::Symbol<xr::sys::pfn::GetInstanceProcAddr> = lib
        .get(b"xrGetInstanceProcAddr\0")
        .map_err(|e| e.to_string())?;
    let gipa: xr::sys::pfn::GetInstanceProcAddr = *gipa;
    crate::loader::record_proc_addr(gipa as *const std::ffi::c_void);

    // The loader stays mapped for the process lifetime: leaking it is both
    // simpler and correct, since `Entry` has no handle to close it with.
    std::mem::forget(lib);
    xr::Entry::from_get_instance_proc_addr(gipa, &()).map_err(|e| e.to_string())
}

/// Stage 7 accessor: the swapchain image bound to `eye` this frame.
///
/// Returns `Nothing` outside a live session, so callers never see a stale
/// handle from a previous session.
pub fn current_handoff(eye: usize) -> crate::texture_handoff::Handoff {
    let mut guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_mut() {
        Some(rt) => match rt.session.as_ref() {
            Some(s) => s.handoff.handoff_for(eye),
            None => crate::texture_handoff::Handoff::Nothing,
        },
        None => crate::texture_handoff::Handoff::Nothing,
    }
}

/// Stage 7 accessor: colour format of the current swapchain (0 when none).
pub fn current_handoff_format() -> i32 {
    let mut guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_mut() {
        Some(rt) => match rt.session.as_ref() {
            Some(s) => s.handoff.format,
            None => 0,
        },
        None => 0,
    }
}

/// Recommended per-eye render size of the live session (width, height).
pub fn render_extent() -> Option<(u32, u32)> {
    let guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .and_then(|rt| rt.session.as_ref())
        .map(|s| s.recommended)
}

/// Locate pose (stage space) and FOV for each eye captured by the last frame.
pub fn current_views() -> Vec<(Pose, [f32; 4])> {
    let guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(s) = guard.as_ref().and_then(|rt| rt.session.as_ref()) else {
        return Vec::new();
    };
    s.raw_views
        .iter()
        .map(|v| {
            (
                Pose {
                    position: [v.pose.position.x, v.pose.position.y, v.pose.position.z],
                    orientation: [
                        v.pose.orientation.x,
                        v.pose.orientation.y,
                        v.pose.orientation.z,
                        v.pose.orientation.w,
                    ],
                },
                [
                    v.fov.angle_left,
                    v.fov.angle_right,
                    v.fov.angle_up,
                    v.fov.angle_down,
                ],
            )
        })
        .collect()
}

/// Pose of the XR camera the app renders from, as reported by the input
/// subsystem for `XRNode.CenterEye` (stage space).
///
/// This is the anchor `deviceAnchorToEyePose` must be relative to: Unity
/// composes the eye pose as `R(anchor) * t_eye_relative`. Anything else (a
/// midpoint, an eye, an interpolation) adds a constant offset in anchor space
/// that differs per eye, which shows up as one eye being displaced.
pub fn eye_anchor() -> Option<Pose> {
    let guard = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let s = guard.as_ref().and_then(|rt| rt.session.as_ref())?;
    if s.raw_views.is_empty() {
        return None;
    }
    let (position, orientation) = head_anchor(&s.raw_views);
    Some(Pose {
        position,
        orientation,
    })
}

/// Head anchor derived from the located eye views: the midpoint of the two eye
/// positions with the *symmetric* head orientation.
///
/// The head orientation is the average of the two eye orientations. Using one
/// eye's orientation (what this used to do) tilts the whole anchor by that
/// eye's toe-out, which is ~7 degrees on a real headset: the published head
/// pose no longer matches the camera, and one eye then renders from a
/// different angle than the other.
///
/// Keeping the head between the eyes is what makes the inter-eye separation
/// symmetric (±IPD/2); anchoring on one eye doubles the distance on the other
/// side.
pub fn head_anchor(views: &[xr::View]) -> ([f32; 3], [f32; 4]) {
    let a = views[0].pose;
    let q = [
        a.orientation.x,
        a.orientation.y,
        a.orientation.z,
        a.orientation.w,
    ];
    if views.len() >= 2 {
        let b = views[1].pose;
        let position = [
            (a.position.x + b.position.x) * 0.5,
            (a.position.y + b.position.y) * 0.5,
            (a.position.z + b.position.z) * 0.5,
        ];
        let orientation = average_orientation(
            [
                a.orientation.x,
                a.orientation.y,
                a.orientation.z,
                a.orientation.w,
            ],
            [
                b.orientation.x,
                b.orientation.y,
                b.orientation.z,
                b.orientation.w,
            ],
        );
        (position, orientation)
    } else {
        ([a.position.x, a.position.y, a.position.z], q)
    }
}

/// Half-way rotation between two unit quaternions `(x, y, z, w)`.
///
/// The eyes only differ by their toe-out, so the normalised sum is the right
/// answer; the sign flip keeps the shortest arc when the runtime reports a
/// negative-`w` quaternion.
fn average_orientation(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
    let s = if dot < 0.0 { -1.0 } else { 1.0 };
    let mut n = [
        a[0] + s * b[0],
        a[1] + s * b[1],
        a[2] + s * b[2],
        a[3] + s * b[3],
    ];
    let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2] + n[3] * n[3]).sqrt();
    if len < 1e-6 {
        // Antipodal inputs: the rotation is undefined, keep `a`.
        return a;
    }
    for v in &mut n {
        *v /= len;
    }
    n
}
/// Copy both of Unity's rendered eye textures into this frame's swapchain image.
///
/// **Never blocks.** `vkQueueWaitIdle` used to run here, which serialised the
/// GPU and starved the compositor: it then logged
/// `Aborting WaitForPresent after 1.000000 seconds` until SteamVR's watchdog
/// killed `vrserver`. The submit is now fire-and-forget; OpenXR orders the copy
/// before the runtime reads the image.
///
/// Two separate eye textures (multi-pass) fill the left and right halves of the
/// shared stereo swapchain. Both copies are recorded into one command buffer so
/// the destination barrier runs exactly once.
fn blit_unity_eyes_for_frame(s: &mut LiveSession) -> bool {
    if s.acquired.is_none() {
        return false;
    }
    let Some(extent) = s.extent else {
        return false;
    };
    let dst_image = match s.handoff.handoff_for(0) {
        crate::texture_handoff::Handoff::Copy(img) => img,
        crate::texture_handoff::Handoff::Nothing => return false,
    };

    let vk = unity_vulkan::unity_vulkan_instance();
    let mut requests = Vec::new();
    for eye in 0..2 {
        let Some(src) = render_source::eye(eye) else {
            continue;
        };
        requests.push(crate::vk_engine::BlitRequest {
            src_image: src.image,
            src_slice: src.slice,
            src_format: src.format,
            src_layout: src.layout,
            src_extent: (src.width, src.height),
            dst_image: dst_image.image,
            dst_format: dst_image.format,
            dst_extent: extent,
            layout: crate::vk_blit::StereoLayout::SideBySide,
            eye,
        });
    }
    if requests.is_empty() {
        return false;
    }
    let ok = crate::vk_engine::run_stereo(vk.as_ref(), &requests);
    if ok {
        crate::shim_debug!(
            "blit: {} eye(s) -> {}x{}",
            requests.len(),
            extent.0,
            extent.1
        );
    } else {
        log::warn!("[openxr-shim] stereo blit failed (src/dst format or extent)");
    }
    ok
}

impl LiveRuntime {
    fn open() -> Option<Self> {
        match load_entry() {
            Ok(entry) => Some(LiveRuntime {
                entry,
                instance: None,
                system: None,
                session: None,
                event_buf: xr::EventDataBuffer::default(),
            }),
            Err(e) => {
                crate::shim_debug!("OpenXR loader unavailable: {e}");
                log::warn!("[openxr-shim] OpenXR loader unavailable: {e}");
                None
            }
        }
    }

    /// Build the Vulkan binding from Unity's objects.
    ///
    /// Returns the reason as a `String` when Unity has not supplied a device,
    /// so `session_CreateSessionIfNeeded` can surface something actionable in
    /// Project Validation instead of a bare `false`.
    fn vulkan_binding(&self) -> Result<xr::vulkan::SessionCreateInfo, String> {
        let vk = unity_vulkan::unity_vulkan_instance().ok_or_else(|| {
            format!(
                "Unity Vulkan device not available: {}",
                unity_vulkan::unavailable_reason()
            )
        })?;

        // Unity exposes a single graphics queue.
        Ok(xr::vulkan::SessionCreateInfo {
            instance: vk.instance as _,
            physical_device: vk.physical_device as _,
            device: vk.device as _,
            queue_family_index: vk.queue_family_index,
            queue_index: 0,
        })
    }

    /// Create the two `XR_EXT_hand_tracking` trackers on first use.
    ///
    /// Unity's XR Hands provider asks for this once per play session through
    /// `UnityOpenXRHands_TryInitialize`; the trackers live here because they
    /// have to share the process' `XrSession` and reference space.
    fn ensure_hand_trackers(&mut self) -> bool {
        let Some(s) = self.session.as_mut() else {
            return false;
        };
        if let Some(trackers) = s.hand_trackers.as_ref() {
            return trackers.iter().any(Option::is_some);
        }

        let left = s.session.create_hand_tracker(xr::Hand::LEFT).ok();
        let right = s.session.create_hand_tracker(xr::Hand::RIGHT).ok();
        let created = left.is_some() || right.is_some();
        log::info!(
            "[openxr-shim] hand tracking: trackers left={} right={}",
            left.is_some(),
            right.is_some()
        );
        if created {
            s.hand_trackers = Some([left, right]);
        }
        created
    }

    /// Locate one hand's 26 joints in the app space for the current frame.
    fn locate_hand_joints(
        &mut self,
        hand: usize,
    ) -> Option<[xr::HandJointLocation; xr::HAND_JOINT_COUNT]> {
        if hand > 1 {
            return None;
        }
        let s = self.session.as_mut()?;
        let trackers = s.hand_trackers.as_ref()?;
        let tracker = trackers[hand].as_ref()?;
        // Joints are predicted for the frame being rendered; without a frame
        // there is no time to ask for yet.
        let time = s.frame?.predicted_display_time;
        let mut joints = s
            .app_space
            .locate_hand_joints(tracker, time)
            .ok()
            .flatten()?;

        // A controller has no abduction sensor, so the fan of its hand
        // skeleton is curl noise (see `hands::normalise_finger_fan`). A real
        // hand tracker reports the fan, and that one is left alone.
        let controller = self
            .instance
            .as_ref()
            .zip(s.actions.as_ref())
            .and_then(|(instance, actions)| {
                interaction_profile(instance, &s.session, actions.paths[hand])
            })
            .is_some_and(|profile| profile.contains("controller"));
        if controller {
            crate::hands::normalise_finger_fan(&mut joints);
        }

        Some(joints)
    }
}

/// Path string of the interaction profile the runtime currently binds to one
/// top-level user path, when it binds one at all.
fn interaction_profile(
    instance: &xr::Instance,
    session: &xr::Session<xr::Vulkan>,
    path: xr::Path,
) -> Option<String> {
    let profile = session.current_interaction_profile(path).ok()?;
    if profile.into_raw() == 0 {
        return None;
    }
    instance.path_to_string(profile).ok()
}

/// Whether the runtime can track hands (`XR_EXT_hand_tracking`).
pub fn hand_tracking_available() -> bool {
    with_live(|rt| rt.ensure_hand_trackers(), false)
}

/// Locate one hand: 0 = left, 1 = right.
pub fn locate_hand_joints(hand: usize) -> Option<[xr::HandJointLocation; xr::HAND_JOINT_COUNT]> {
    with_live(|rt| rt.locate_hand_joints(hand), None)
}

impl OpenXrRuntime for LiveRuntime {
    fn create_instance(&mut self, app_name: &str, api_minor: u16) -> Result<Handle, XrStatus> {
        if let Some(instance) = self.instance.as_ref() {
            return Ok(Handle(instance.as_raw().into_raw()));
        }

        let app = xr::ApplicationInfo {
            application_name: app_name,
            application_version: 1,
            engine_name: "Unity",
            engine_version: 0,
            api_version: xr::Version::new(1, api_minor, 0),
        };

        let mut ext = xr::ExtensionSet::default();
        // Only the v1 Vulkan binding is used: the session is created with the
        // `VkInstance`/`VkDevice` Unity already owns, which is
        // `XR_KHR_vulkan_enable`. Advertising `enable2` as well makes some
        // runtimes (SteamVR) take the "runtime creates the device" path, which
        // then faults on Vulkan entry points nobody supplied.
        ext.khr_vulkan_enable = true;

        let available = self.available_extensions();
        if available.iter().any(|e| e == "XR_EXT_hand_tracking") {
            ext.ext_hand_tracking = true;
        }

        let instance = self
            .entry
            .create_instance(&app, &ext, &[], &())
            .map_err(map_err)?;

        if let Ok(props) = instance.properties() {
            *RUNTIME_NAME.lock().unwrap_or_else(|e| e.into_inner()) = props.runtime_name;
        }

        let interesting: Vec<&str> = available
            .iter()
            .map(String::as_str)
            .filter(|e| e.contains("hand") || e.contains("palm") || e.contains("eye"))
            .collect();
        log::info!(
            "[openxr-shim] runtime: {} extension(s), hand/palm/eye: {interesting:?}",
            available.len()
        );
        crate::state::state().available_extensions = available;

        let raw_instance = instance.as_raw().into_raw();
        self.instance = Some(instance);
        Ok(Handle(raw_instance))
    }

    fn get_system(&mut self, _instance: Handle) -> Result<Handle, XrStatus> {
        if let Some(sys) = self.system {
            return Ok(Handle(sys.into_raw()));
        }
        let instance = self.instance.as_ref().ok_or(XrStatus::CallOrderInvalid)?;
        let sys = instance
            .system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)
            .map_err(map_err)?;
        self.system = Some(sys);
        Ok(Handle(sys.into_raw()))
    }

    fn runtime_name(&self) -> &str {
        let guard = RUNTIME_NAME.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            std::str::from_utf8_unchecked(std::slice::from_raw_parts(guard.as_ptr(), guard.len()))
        }
    }

    fn runtime_version(&self) -> u64 {
        self.instance
            .as_ref()
            .and_then(|i| i.properties().ok())
            .map(|p| p.runtime_version.into_raw())
            .unwrap_or(0)
    }

    fn available_extensions(&self) -> Vec<String> {
        self.entry
            .enumerate_extensions()
            .map(|set| {
                set.names()
                    .into_iter()
                    .map(|n| String::from_utf8_lossy(n).trim_end_matches('\0').to_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Now a real check: the session needs Unity's Vulkan device, which arrives
    /// through `UnityPluginLoad`.
    fn graphics_requirements(&mut self, _system: Handle) -> Option<String> {
        if let Some(reason) = crate::gfx::unsupported_reason(crate::gfx::current()) {
            return Some(reason);
        }
        let instance = self.instance.as_ref()?;
        let system = self.system?;

        // Ask the runtime what it needs before touching Unity's device.
        // `Instance::vulkan()` is private, so go through the `Graphics` trait.
        if let Err(e) = <xr::Vulkan as xr::Graphics>::requirements(instance, system) {
            return Some(format!("xrGetVulkanGraphicsRequirementsKHR failed: {e}"));
        }

        self.vulkan_binding().err()
    }

    fn create_session(&mut self, _system: Handle) -> Result<Handle, XrStatus> {
        if let Some(existing) = self.session.as_ref() {
            return Ok(Handle(existing.session.as_raw().into_raw()));
        }

        let instance = self.instance.clone().ok_or(XrStatus::CallOrderInvalid)?;
        let system = self.system.ok_or(XrStatus::CallOrderInvalid)?;
        let mut info = self
            .vulkan_binding()
            .map_err(|_| XrStatus::FunctionUnsupported)?;

        // The runtime must be asked which `VkPhysicalDevice` it wants for *this*
        // `VkInstance` before the session is created, otherwise SteamVR fails
        // with "failed to call xrGetVulkanGraphicsDevice before
        // xrCreateSession". Unity's preferred device is only a hint; when the
        // runtime names a different one, that one is authoritative.
        let runtime_device = unsafe { instance.vulkan_graphics_device(system, info.instance as _) };
        match runtime_device {
            Ok(device) if !device.is_null() && !std::ptr::eq(device, info.physical_device as _) => {
                log::info!(
                    "[openxr-shim] xrGetVulkanGraphicsDevice picked a device different from Unity's; using the runtime's"
                );
                info.physical_device = device as _;
            }
            Ok(_) => log::info!("[openxr-shim] xrGetVulkanGraphicsDevice matched Unity's device"),
            Err(error) => {
                log::warn!("[openxr-shim] xrGetVulkanGraphicsDevice failed: {error}");
            }
        }

        // SAFETY: `info` holds Unity's live VkInstance/VkDevice; `xr` keeps the
        // session alive in `LiveSession` for as long as it exists.
        let (session, waiter, stream) = unsafe {
            instance
                .create_session::<xr::Vulkan>(system, &info)
                .map_err(map_err)?
        };

        // STAGE is the floor-level space: without it the head pose is relative to
        // wherever the head was at start-up, its Y stays 0 and the whole avatar
        // ends up lying on the floor. Loud logging because the difference is
        // invisible until you look at the pose values.
        let mut used = "STAGE";
        let app_space = match session
            .create_reference_space(xr::ReferenceSpaceType::STAGE, xr::Posef::IDENTITY)
        {
            Ok(space) => space,
            Err(e) => {
                log::warn!(
                    "[openxr-shim] STAGE reference space unavailable ({e}): falling back to LOCAL, \
                     the head pose will have no floor offset"
                );
                used = "LOCAL";
                session
                    .create_reference_space(xr::ReferenceSpaceType::LOCAL, xr::Posef::IDENTITY)
                    .map_err(map_err)?
            }
        };
        log::info!("[openxr-shim] reference space: {used}");

        // Ask the runtime for the recommended per-eye render size. With no
        // answer we fall back to the historical default.
        let recommended = instance
            .enumerate_view_configuration_views(system, xr::ViewConfigurationType::PRIMARY_STEREO)
            .ok()
            .and_then(|views| {
                views
                    .iter()
                    .map(|v| {
                        (
                            v.recommended_image_rect_width,
                            v.recommended_image_rect_height,
                        )
                    })
                    .fold(None, |acc: Option<(u32, u32)>, (w, h)| {
                        Some(match acc {
                            Some((aw, ah)) => (aw.max(w), ah.max(h)),
                            None => (w, h),
                        })
                    })
            })
            .filter(|&(w, h)| w > 0 && h > 0)
            .unwrap_or(DEFAULT_EXTENT);
        log::info!(
            "[openxr-shim] recommended per-eye size {recommended:?} (stereo swapchain {}x{})",
            recommended.0 * 2,
            recommended.1
        );

        // Controllers: build the action graph now that the session exists.
        // Failures are non-fatal — rendering still works without hands.
        let mut actions = HandActions::create(&instance, &session);
        let raw_session = session.as_raw().into_raw();

        self.session = Some(LiveSession {
            session,
            waiter,
            stream,
            system,
            app_space,
            frame: None,
            swapchain: None,
            acquired: None,
            extent: None,
            format: None,
            raw_views: Vec::new(),
            handoff: ImageHandoff::new(),
            recommended,
            actions: actions.take(),
            hand_trackers: None,
        });
        Ok(Handle(raw_session))
    }

    fn begin_session(&mut self, _session: Handle) -> Result<(), XrStatus> {
        let s = self.session.as_ref().ok_or(XrStatus::CallOrderInvalid)?;
        let r = s
            .session
            .begin(xr::ViewConfigurationType::PRIMARY_STEREO)
            .map_err(map_err)?;
        sys_to_status(r)
    }

    fn end_session(&mut self, _session: Handle) -> Result<(), XrStatus> {
        crate::xr_input::disconnect_all();
        let s = self.session.as_ref().ok_or(XrStatus::CallOrderInvalid)?;
        let r = s.session.end().map_err(map_err)?;
        sys_to_status(r)
    }

    fn destroy_session(&mut self, _session: Handle) -> Result<(), XrStatus> {
        self.session = None;
        Ok(())
    }

    fn wait_frame(&mut self, _session: Handle) -> Result<FrameState, XrStatus> {
        let _stage = StageGuard::new("xrWaitFrame");
        let s = self.session.as_mut().ok_or(XrStatus::CallOrderInvalid)?;
        let frame = s.waiter.wait().map_err(map_err)?;
        s.frame = Some(frame);
        Ok(FrameState {
            predicted_display_time: frame.predicted_display_time.as_nanos(),
            predicted_display_period: frame.predicted_display_period.as_nanos(),
            should_render: frame.should_render,
        })
    }

    fn begin_frame(&mut self, _session: Handle) -> Result<(), XrStatus> {
        let _stage = StageGuard::new("xrBeginFrame");
        let s = self.session.as_mut().ok_or(XrStatus::CallOrderInvalid)?;
        s.stream.begin().map_err(map_err)
    }

    fn locate_views(&mut self, _session: Handle, views: &mut [ViewState]) -> Result<(), XrStatus> {
        let _stage = StageGuard::new("xrLocateViews");
        let s = self.session.as_mut().ok_or(XrStatus::CallOrderInvalid)?;
        let frame = s.frame.ok_or(XrStatus::CallOrderInvalid)?;

        let (flags, raw) = s
            .session
            .locate_views(
                xr::ViewConfigurationType::PRIMARY_STEREO,
                frame.predicted_display_time,
                &s.app_space,
            )
            .map_err(map_err)?;

        // First frame (or a resolution change) builds the swapchain from the
        // recommended view size, then acquires the image Unity will render to.
        if !raw.is_empty() {
            // `openxr` 0.22 exposes only pose/fov per view, so the render size
            // comes from the runtime's recommendation (single eye) or, once
            // created, the existing swapchain extent.
            let extent = s.extent.unwrap_or_else(|| s.stereo_extent());
            if extent.0 > 0 && extent.1 > 0 {
                s.ensure_swapchain(extent)?;
                if s.acquired.is_none() {
                    let image = s.acquire_image(&frame)?;
                    // Both eyes render into the same image (split by sub-rect).
                    s.handoff.clear_frame();
                    let eyes = s.raw_views.len().max(1);
                    s.handoff.bind_eye(0, image);
                    if eyes > 1 {
                        s.handoff.bind_eye(1, image);
                    }
                }
            }
        }
        s.raw_views = raw.clone();

        // Publish the head pose. Nothing else fills these fields, so without
        // this the HMD device always reports `isTracked = false` and Nox.XR
        // never gets a head pose. Published before `actions.update` so its own
        // get/publish round-trip preserves the values.
        //
        // The head is the **midpoint of the two eye views**, not the left eye:
        // both eyes are then symmetric about the head (±IPD/2) and the display
        // provider uses the same anchor. Using one eye as the anchor double the
        // inter-eye separation on the other side (wrong stereo).
        if !raw.is_empty() {
            let (pos, q) = head_anchor(&raw);
            let mut snapshot = crate::input_state::get();
            snapshot.head_position = pos;
            snapshot.head_rotation = q;
            snapshot.head_tracked = flags.contains(
                xr::ViewStateFlags::POSITION_VALID | xr::ViewStateFlags::ORIENTATION_VALID,
            );
            crate::input_state::publish(snapshot);
        }

        // Refresh controller poses/states for the Unity input provider. Uses
        // the app space and the frame's predicted display time, matching the
        // space the views were located in.
        if let Some(actions) = s.actions.as_ref() {
            actions.update(
                &s.session,
                &s.app_space,
                frame.predicted_display_time,
                self.instance.as_ref(),
            );
        }
        let ori = xr::ViewStateFlags::ORIENTATION_VALID | xr::ViewStateFlags::ORIENTATION_TRACKED;
        let pos = xr::ViewStateFlags::POSITION_VALID | xr::ViewStateFlags::POSITION_TRACKED;

        for (out, v) in views.iter_mut().zip(raw.iter()) {
            out.pose = Pose {
                position: [v.pose.position.x, v.pose.position.y, v.pose.position.z],
                orientation: [
                    v.pose.orientation.x,
                    v.pose.orientation.y,
                    v.pose.orientation.z,
                    v.pose.orientation.w,
                ],
            };
            out.fov = [
                v.fov.angle_left,
                v.fov.angle_right,
                v.fov.angle_up,
                v.fov.angle_down,
            ];
            out.orientation_valid = flags.contains(ori);
            out.position_valid = flags.contains(pos);
        }
        Ok(())
    }

    fn end_frame(&mut self, _session: Handle, should_render: bool) -> Result<(), XrStatus> {
        let _stage = StageGuard::new("xrEndFrame");
        FRAMES.fetch_add(1, Ordering::Relaxed);
        let s = self.session.as_mut().ok_or(XrStatus::CallOrderInvalid)?;
        let frame = s.frame.ok_or(XrStatus::CallOrderInvalid)?;

        // The runtime only accepts a projection layer while it is compositing
        // this app. Submitting one earlier is rejected (SteamVR answers
        // XR_ERROR_LAYER_INVALID), and repeating that submission after the
        // runtime has torn the layer down is what crashed the process inside
        // `xrEndFrame`. So: no content wanted -> submit an empty frame, which
        // every runtime accepts and which still advances the session.
        if !should_render {
            s.release_image();
            note_present("empty: should_render=false");
            let empty: [&xr::CompositionLayerBase<xr::Vulkan>; 0] = [];
            return s
                .stream
                .end(
                    frame.predicted_display_time,
                    xr::EnvironmentBlendMode::OPAQUE,
                    &empty,
                )
                .map_err(map_err);
        }

        // Present when we have a located frame *and* Unity actually produced an
        // eye image this frame. Submitting a swapchain image that was never
        // blitted fails validation in the runtime (XR_ERROR_LAYER_INVALID).
        let has_image = s.swapchain.is_some() && s.acquired.is_some();
        if !has_image {
            note_present("empty: no acquired image");
            let empty: [&xr::CompositionLayerBase<xr::Vulkan>; 0] = [];
            return s
                .stream
                .end(
                    frame.predicted_display_time,
                    xr::EnvironmentBlendMode::OPAQUE,
                    &empty,
                )
                .map_err(map_err);
        }

        // Copy Unity's rendered eye textures into the swapchain image before we
        // hand it to the runtime. Done before `chain` is borrowed, since the
        // blit engine takes `&mut` on the session.
        let blitted = blit_unity_eyes_for_frame(s);
        render_source::clear();
        if !blitted {
            // No usable source this frame: submit without a layer rather than
            // an image the runtime would reject.
            note_present("empty: no blit source");
            s.release_image();
            let empty: [&xr::CompositionLayerBase<xr::Vulkan>; 0] = [];
            return s
                .stream
                .end(
                    frame.predicted_display_time,
                    xr::EnvironmentBlendMode::OPAQUE,
                    &empty,
                )
                .map_err(map_err);
        }

        // THE ordering that matters: release the image *before* `xrEndFrame`.
        //
        // `xrEndFrame` references, for each swapchain, the image index of the
        // most recent `xrReleaseSwapchainImage` call, and it *must* return
        // `XR_ERROR_LAYER_INVALID` for a layer that references a swapchain with
        // no released image. Ending the frame first (then releasing) made every
        // single frame invalid, which is what kept the session in SYNCHRONIZED
        // and eventually tripped SteamVR's runtime into a null jump.
        note_present("content");
        s.release_image();

        let Some(chain) = s.swapchain.as_ref() else {
            // Raced with a session teardown: submit without a layer rather
            // than panic inside an extern "C" frame, which aborts the process.
            let empty: [&xr::CompositionLayerBase<xr::Vulkan>; 0] = [];
            return s
                .stream
                .end(
                    frame.predicted_display_time,
                    xr::EnvironmentBlendMode::OPAQUE,
                    &empty,
                )
                .map_err(map_err);
        };

        let views: Vec<xr::CompositionLayerProjectionView<xr::Vulkan>> = s
            .views_for_projection()
            .into_iter()
            .map(|v| {
                xr::CompositionLayerProjectionView::new()
                    .pose(v.pose)
                    .fov(v.fov)
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(chain)
                            .image_rect(v.sub_rect),
                    )
            })
            .collect();

        let projection = xr::CompositionLayerProjection::new()
            .layer_flags(xr::CompositionLayerFlags::EMPTY)
            .space(&s.app_space)
            .views(&views);

        let first_present = !PRESENT_LOGGED.swap(true, Ordering::Relaxed);
        if first_present {
            log::info!("[openxr-shim] vk: presenting {} view(s)", views.len());
        }
        // POSE DIAG: what we hand the compositor. Uses the located views we
        // already hold (`s.raw_views`), which is what the layer is built from.
        {
            static POSE_LOGS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let k = POSE_LOGS.fetch_add(1, Ordering::Relaxed);
            if k < 5 || k % 600 == 599 {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as i64)
                    .unwrap_or(0);
                let dt_ms = (frame.predicted_display_time.as_nanos() - now) as f64 / 1e6;
                let raw = &s.raw_views;
                if let Some(v0) = raw.first() {
                    let v1 = raw.get(1).unwrap_or(v0);
                    let yaw = |q: &xr::Quaternionf| {
                        (2.0 * (q.w as f64 * q.y as f64 + q.x as f64 * q.z as f64))
                            .atan2(1.0 - 2.0 * (q.y as f64 * q.y as f64 + q.z as f64 * q.z as f64))
                            .to_degrees()
                    };
                    log::info!(
                        "[openxr-shim] layer #{k}: dT={dt_ms:+.2}ms yawL={:.2} yawR={:.2} posL=({:.4},{:.4},{:.4}) posR=({:.4},{:.4},{:.4}) fovL=[{:.4},{:.4},{:.4},{:.4}] fovR=[{:.4},{:.4},{:.4},{:.4}]",
                        yaw(&v0.pose.orientation),
                        yaw(&v1.pose.orientation),
                        v0.pose.position.x, v0.pose.position.y, v0.pose.position.z,
                        v1.pose.position.x, v1.pose.position.y, v1.pose.position.z,
                        v0.fov.angle_left, v0.fov.angle_right, v0.fov.angle_up, v0.fov.angle_down,
                        v1.fov.angle_left, v1.fov.angle_right, v1.fov.angle_up, v1.fov.angle_down,
                    );
                }
            }
        }
        crate::crashlog::mark("xrEndFrame: enter");
        let result = s
            .stream
            .end(
                frame.predicted_display_time,
                xr::EnvironmentBlendMode::OPAQUE,
                &[&projection],
            )
            .map_err(map_err);
        crate::crashlog::mark("xrEndFrame: returned");

        if let Err(e) = &result {
            // The spec says to discard a frame that failed rather than resubmit
            // it with different parameters; just make sure the failure is
            // visible without flooding the log.
            static REJECTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let rejects = REJECTS.fetch_add(1, Ordering::Relaxed) + 1;
            if rejects <= 5 || rejects % 500 == 1 {
                log::warn!("[openxr-shim] xrEndFrame rejected the layer ({e}), #{rejects}");
            }
            return result;
        }
        if first_present {
            log::info!("[openxr-shim] vk: presented");
        }
        Ok(())
    }

    fn locate_app_space(&mut self, _session: Handle) -> Result<(Pose, i64), XrStatus> {
        let s = self.session.as_ref().ok_or(XrStatus::CallOrderInvalid)?;
        let time = s
            .frame
            .map(|f| f.predicted_display_time)
            .map(|t| t.as_nanos())
            .unwrap_or(0);

        let loc = s
            .app_space
            .locate(&s.app_space, xr::Time::from_nanos(time))
            .map_err(map_err)?;

        Ok((
            Pose {
                position: [
                    loc.pose.position.x,
                    loc.pose.position.y,
                    loc.pose.position.z,
                ],
                orientation: [
                    loc.pose.orientation.x,
                    loc.pose.orientation.y,
                    loc.pose.orientation.z,
                    loc.pose.orientation.w,
                ],
            },
            time,
        ))
    }

    fn poll_event(&mut self, _session: Handle) -> Option<RuntimeEvent> {
        let instance = self.instance.as_ref()?;
        let mut buf = std::mem::take(&mut self.event_buf);
        let ev = match instance.poll_event(&mut buf) {
            Ok(Some(ev)) => match &ev {
                xr::Event::SessionStateChanged(e) => {
                    Some(RuntimeEvent::SessionStateChanged(conv_state(e.state())))
                }
                xr::Event::InteractionProfileChanged(_) => {
                    Some(RuntimeEvent::InteractionProfileChanged)
                }
                _ => Some(RuntimeEvent::Other(0)),
            },
            _ => None,
        };
        self.event_buf = buf;
        ev
    }
}

#[cfg(test)]
mod swapchain_math {
    use super::eye_sub_rect;

    #[test]
    fn single_view_uses_full_image() {
        let r = eye_sub_rect(0, 1, 2048, 2048);
        assert_eq!(r.offset.x, 0);
        assert_eq!(r.offset.y, 0);
        assert_eq!(r.extent.width, 2048);
        assert_eq!(r.extent.height, 2048);
    }

    #[test]
    fn stereo_splits_left_and_right() {
        let left = eye_sub_rect(0, 2, 4096, 2048);
        let right = eye_sub_rect(1, 2, 4096, 2048);
        assert_eq!((left.offset.x, left.extent.width), (0, 2048));
        assert_eq!((right.offset.x, right.extent.width), (2048, 2048));
        assert_eq!(left.extent.height, 2048);
    }

    #[test]
    fn stereo_halves_do_not_overlap() {
        let left = eye_sub_rect(0, 2, 1000, 500);
        let right = eye_sub_rect(1, 2, 1000, 500);
        assert_eq!(left.offset.x + left.extent.width, right.offset.x);
    }

    #[test]
    fn stereo_covers_full_width() {
        let left = eye_sub_rect(0, 2, 1024, 1024);
        let right = eye_sub_rect(1, 2, 1024, 1024);
        assert_eq!(
            left.extent.width + right.extent.width,
            1024,
            "both halves must tile the image exactly"
        );
    }

    #[test]
    fn odd_width_does_not_overflow() {
        // 2049 px: halves are 1024 each, one pixel unused rather than out of bounds.
        let left = eye_sub_rect(0, 2, 2049, 100);
        let right = eye_sub_rect(1, 2, 2049, 100);
        assert_eq!(left.extent.width, 1024);
        assert!(right.offset.x + right.extent.width <= 2049);
    }

    #[test]
    fn degenerate_extent_is_safe() {
        let r = eye_sub_rect(0, 2, 0, 0);
        assert_eq!((r.extent.width, r.extent.height), (0, 0));
    }
}

#[cfg(test)]
mod sub_rect_tests {
    use super::eye_sub_rect;

    #[test]
    fn mono_uses_whole_image() {
        let r = eye_sub_rect(0, 1, 2048, 1024);
        assert_eq!((r.offset.x, r.offset.y), (0, 0));
        assert_eq!((r.extent.width, r.extent.height), (2048, 1024));
    }

    #[test]
    fn stereo_splits_left_right() {
        let l = eye_sub_rect(0, 2, 4096, 2048);
        let r = eye_sub_rect(1, 2, 4096, 2048);
        assert_eq!((l.offset.x, l.extent.width), (0, 2048));
        assert_eq!((r.offset.x, r.extent.width), (2048, 2048));
        assert_eq!(l.extent.height, 2048);
    }

    #[test]
    fn halves_tile_exactly_without_overlap() {
        let l = eye_sub_rect(0, 2, 1000, 500);
        let r = eye_sub_rect(1, 2, 1000, 500);
        assert_eq!(l.offset.x + l.extent.width, r.offset.x);
        assert_eq!(l.extent.width + r.extent.width, 1000);
    }

    #[test]
    fn odd_width_stays_in_bounds() {
        let r = eye_sub_rect(1, 2, 2049, 100);
        assert!(r.offset.x + r.extent.width <= 2049);
    }

    #[test]
    fn zero_extent_is_safe() {
        let r = eye_sub_rect(0, 2, 0, 0);
        assert_eq!((r.extent.width, r.extent.height), (0, 0));
    }
}
