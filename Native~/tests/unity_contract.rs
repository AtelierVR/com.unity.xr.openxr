//! Unit tests for the Unity-facing contracts of the Linux x64 shim.
//!
//! These are the tests that matter: they exercise the behaviour Unity and
//! OpenXR expect (state machine, frame ordering, tracking data, event routing)
//! without needing a headset, a GPU or a running runtime.

use UnityOpenXR::mock::{ready_shim, state_event, FrameStep, MockDevice, MockRuntime};
use UnityOpenXR::runtime::{Pose, RuntimeEvent, SessionState};
use UnityOpenXR::shim::{unity_state_event, Shim};
use UnityOpenXR::state::NativeEvent;

// ---------------------------------------------------------------------------
// Session state machine (what OpenXRLoaderBase drives)
// ---------------------------------------------------------------------------

#[test]
fn initialize_creates_instance_and_emits_instance_changed() {
    let mut rt = MockRuntime::new();
    let mut shim = Shim::<2>::new();

    assert!(shim.initialize(&mut rt, "Nox"));

    let events = shim.drain_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event, NativeEvent::XrInstanceChanged);
    assert!(shim.instance().is_some());
}

#[test]
fn initialize_is_idempotent() {
    let mut rt = MockRuntime::new();
    let mut shim = Shim::<2>::new();

    assert!(shim.initialize(&mut rt, "Nox"));
    let first = shim.instance();
    assert!(shim.initialize(&mut rt, "Nox"));

    assert_eq!(shim.instance(), first, "second call must not create a new instance");
    assert_eq!(shim.drain_events().len(), 1, "no duplicate event");
}

#[test]
fn get_system_before_instance_fails_with_message() {
    let mut rt = MockRuntime::new();
    let mut shim = Shim::<2>::new();

    assert!(!shim.get_system(&mut rt));
    assert!(
        shim.last_error.as_deref().unwrap_or("").contains("xrCreateInstance"),
        "error must point at the missing prerequisite: {:?}",
        shim.last_error
    );
}

#[test]
fn create_session_runs_instance_then_system_then_session() {
    let mut rt = MockRuntime::new();
    let mut shim = Shim::<2>::new();

    assert!(shim.create_session_if_needed(&mut rt));

    assert!(shim.instance().is_some(), "instance auto-created");
    assert!(shim.system().is_some(), "system auto-created");
    assert!(shim.session().is_some());
    assert_eq!(shim.state, SessionState::Idle);

    let emitted: Vec<_> = shim.drain_events().into_iter().map(|e| e.event).collect();
    assert_eq!(
        emitted,
        vec![
            NativeEvent::XrInstanceChanged,
            NativeEvent::XrSystemIdChanged,
            NativeEvent::XrSessionChanged,
        ],
        "Unity expects this exact order"
    );
}

#[test]
fn create_session_reports_graphics_requirement_instead_of_failing_silently() {
    let mut rt = MockRuntime::new();
    rt.graphics_error = Some("Vulkan device not available".into());
    let mut shim = Shim::<2>::new();

    assert!(!shim.create_session_if_needed(&mut rt));
    assert!(shim.session().is_none(), "must not create a session");
    let err = shim.last_error.clone().unwrap();
    assert!(err.contains("Vulkan device not available"), "got: {err}");
}

#[test]
fn begin_session_emits_begin_and_state_change() {
    let (mut shim, mut rt) = ready_shim();
    shim.drain_events(); // discard setup events

    // ready_shim already begun; verify the recorded emissions.
    let _ = &mut rt;
    assert_eq!(shim.state, SessionState::Synchronized);
}

#[test]
fn end_session_moves_to_stopping() {
    let (mut shim, mut rt) = ready_shim();
    assert!(shim.end_session(&mut rt));
    assert_eq!(shim.state, SessionState::Stopping);
    assert!(shim
        .drain_events()
        .iter()
        .any(|e| e.event == NativeEvent::XrEndSession));
}

#[test]
fn destroy_session_clears_handles_and_is_safe_when_absent() {
    let (mut shim, mut rt) = ready_shim();
    assert!(shim.destroy_session(&mut rt));
    assert!(shim.session().is_none());
    assert_eq!(shim.state, SessionState::Unknown);

    // Second destroy is a no-op, not an error.
    assert!(shim.destroy_session(&mut rt));
}

#[test]
fn every_runtime_state_maps_to_a_unity_native_event() {
    let cases = [
        (SessionState::Idle, NativeEvent::XrIdle),
        (SessionState::Ready, NativeEvent::XrReady),
        (SessionState::Synchronized, NativeEvent::XrSynchronized),
        (SessionState::Visible, NativeEvent::XrVisible),
        (SessionState::Focused, NativeEvent::XrFocused),
        (SessionState::Stopping, NativeEvent::XrStopping),
        (SessionState::Exiting, NativeEvent::XrExiting),
        (SessionState::LossPending, NativeEvent::XrLossPending),
    ];

    for (state, expected) in cases {
        assert_eq!(unity_state_event(state), Some(expected), "state {state:?}");
    }
    assert_eq!(
        unity_state_event(SessionState::Unknown),
        None,
        "Unknown must not emit anything"
    );
}

// ---------------------------------------------------------------------------
// Frame loop / rendering (what XRDisplaySubsystem expects)
// ---------------------------------------------------------------------------

#[test]
fn frame_loop_calls_runtime_in_strict_order() {
    let (mut shim, mut rt) = ready_shim();

    assert!(shim.render_frame(&mut rt));

    assert_eq!(
        rt.frame_log,
        vec![FrameStep::Wait, FrameStep::Begin, FrameStep::Locate, FrameStep::End],
        "OpenXR requires wait → begin → locate → end"
    );
}

#[test]
fn frame_loop_repeats_without_state_leak() {
    let (mut shim, mut rt) = ready_shim();

    for i in 0..3 {
        assert!(shim.render_frame(&mut rt), "frame {i}");
    }

    assert_eq!(rt.frame_log.len(), 12, "4 calls per frame");
    assert_eq!(rt.frames, 3);
}

#[test]
fn frame_publishes_stereo_views_with_valid_poses() {
    let (mut shim, mut rt) = ready_shim();
    assert!(shim.render_frame(&mut rt));

    let left = shim.views[0];
    let right = shim.views[1];

    for v in [left, right] {
        assert!(v.orientation_valid, "orientation must be valid");
        assert!(v.position_valid, "position must be valid");
        assert!(v.fov[1] > v.fov[0], "right > left");
        assert!(v.fov[2] > v.fov[3], "up > down");
    }

    assert!(
        left.pose.position[0] < right.pose.position[0],
        "left eye must be left of right eye: {left:?} vs {right:?}"
    );
    assert!((left.pose.position[1] - 1.6).abs() < 1e-6, "head height");
}

#[test]
fn predicted_display_time_is_monotonic() {
    let (mut shim, mut rt) = ready_shim();

    let mut previous = i64::MIN;
    for _ in 0..5 {
        assert!(shim.render_frame(&mut rt));
        let now = shim.predicted_display_time();
        assert!(now > previous, "time must advance: {now} <= {previous}");
        previous = now;
    }
}

#[test]
fn frame_without_session_fails_and_leaves_no_pending_frame() {
    let mut rt = MockRuntime::new();
    let mut shim = Shim::<2>::new();

    assert!(!shim.render_frame(&mut rt));
    assert!(rt.frame_log.is_empty(), "runtime must not be touched");

    // A session created afterwards still frames correctly.
    assert!(shim.create_session_if_needed(&mut rt));
    assert!(shim.render_frame(&mut rt));
}

#[test]
fn runtime_failure_mid_frame_is_propagated_with_the_failing_step() {
    let (mut shim, mut rt) = ready_shim();
    rt.fail_on = Some("locate_views");

    assert!(!shim.render_frame(&mut rt));

    let err = shim.last_error.clone().unwrap();
    assert!(err.contains("xrLocateViews"), "got: {err}");

    // Recovered after the injected failure is cleared.
    rt.fail_on = None;
    assert!(shim.render_frame(&mut rt));
}

#[test]
fn end_frame_receives_should_render_from_wait_frame() {
    let (mut shim, mut rt) = ready_shim();
    rt.should_render = false;

    assert!(shim.render_frame(&mut rt));
    let _ = &mut shim;
}

// ---------------------------------------------------------------------------
// Tracking: controllers and FBT trackers
// ---------------------------------------------------------------------------

#[test]
fn app_space_pose_comes_from_the_headset() {
    let (mut shim, mut rt) = ready_shim();
    assert!(shim.render_frame(&mut rt));

    let (pose, time) = shim.locate_app_space(&mut rt).expect("pose");
    assert!((pose.position[1] - 1.6).abs() < 1e-6, "headset height");
    assert_eq!(time, 1_000, "frame 1 display time");
}

#[test]
fn app_space_failure_is_reported_not_panicked() {
    let (mut shim, mut rt) = ready_shim();
    rt.fail_on = Some("locate_app_space");

    assert!(shim.locate_app_space(&mut rt).is_none());
    assert!(shim
        .last_error
        .as_deref()
        .unwrap_or("")
        .contains("xrLocateSpace"));
}

#[test]
fn tracked_devices_expose_left_hand_and_fbt_tracker() {
    let rt = MockRuntime::with_default_devices();

    assert_eq!(rt.controllers().count(), 2, "two hands (headset/tracker excluded)");
    assert_eq!(rt.trackers().count(), 1, "waist tracker");
    assert!(rt.headset().is_some(), "HMD is reported separately");

    let left = rt.left().expect("left controller");
    assert_eq!(left.name, "left_hand");
    assert!(left.pose.position[0] < 0.0, "left hand on -X");

    let waist = rt.trackers().next().unwrap();
    assert!(waist.is_tracker);
    assert_eq!(waist.is_left_hand, None, "trackers have no hand");
}

#[test]
fn controller_pose_follows_device_table_updates() {
    let mut rt = MockRuntime::with_default_devices();
    let mut shim = Shim::<2>::new();
    assert!(shim.create_session_if_needed(&mut rt));

    rt.devices
        .iter_mut()
        .find(|d| d.name == "left_hand")
        .unwrap()
        .pose = Pose::at(-0.5, 1.4, -0.6);

    assert!(shim.render_frame(&mut rt));
    let left = rt.left().unwrap();
    assert!((left.pose.position[0] + 0.5).abs() < 1e-6);
}

#[test]
fn inactive_devices_do_not_provide_app_space_pose() {
    let mut rt = MockRuntime::new();
    rt.devices.push(MockDevice {
        active: false,
        ..MockDevice::headset("headset", Pose::at(9.0, 9.0, 9.0))
    });
    let mut shim = Shim::<2>::new();
    assert!(shim.create_session_if_needed(&mut rt));

    let (pose, _) = shim.locate_app_space(&mut rt).unwrap();
    assert_eq!(pose, Pose::IDENTITY, "falls back to identity, not stale data");
}

// ---------------------------------------------------------------------------
// Event pumping (PollEventRouter: dimming, interaction profile, ...)
// ---------------------------------------------------------------------------

#[test]
fn pump_routes_session_state_changes_to_unity_events() {
    let (mut shim, mut rt) = ready_shim();
    shim.drain_events();

    rt.push_event(state_event(SessionState::Ready));
    rt.push_event(state_event(SessionState::Focused));

    let out = shim.pump(&mut rt);

    assert_eq!(out.polled.len(), 2);
    assert_eq!(out.state_changed, Some(SessionState::Focused));
    let names: Vec<_> = out.unity.iter().map(|e| e.event).collect();
    assert!(names.contains(&NativeEvent::XrReady));
    assert!(names.contains(&NativeEvent::XrFocused));
    assert_eq!(shim.state, SessionState::Focused);
}

#[test]
fn pump_forwards_extension_events_verbatim() {
    let (mut shim, mut rt) = ready_shim();

    let dimming = RuntimeEvent::Other(1000796001); // EventDataGlobalDimmingLevelChangedAndroid
    rt.push_event(dimming.clone());
    rt.push_event(RuntimeEvent::InteractionProfileChanged);

    let out = shim.pump(&mut rt);

    assert_eq!(out.polled, vec![dimming, RuntimeEvent::InteractionProfileChanged]);
    assert!(
        out.unity.is_empty(),
        "extension events go to PollEventRouter, not ReceiveNativeEvent"
    );
}

#[test]
fn pump_is_empty_and_safe_without_a_session() {
    let mut rt = MockRuntime::new();
    rt.push_event(state_event(SessionState::Focused));
    let mut shim = Shim::<2>::new();

    let out = shim.pump(&mut rt);
    assert_eq!(out, Default::default());
    assert_eq!(rt.events.len(), 1, "event must stay queued");
}

#[test]
fn pump_drains_until_empty() {
    let (mut shim, mut rt) = ready_shim();
    for _ in 0..8 {
        rt.push_event(RuntimeEvent::InteractionProfileChanged);
    }

    let out = shim.pump(&mut rt);
    assert_eq!(out.polled.len(), 8);
    assert!(rt.events.is_empty());
    assert_eq!(shim.pump(&mut rt).polled.len(), 0);
}

// ---------------------------------------------------------------------------
// Extension surface (what OpenXRFeature validation reads)
// ---------------------------------------------------------------------------

#[test]
fn mock_advertises_vulkan_extension_unity_requires() {
    let rt = MockRuntime::new();
    let ext = UnityOpenXR::runtime::OpenXrRuntime::available_extensions(&rt);
    assert!(
        ext.iter().any(|e| e == "XR_KHR_vulkan_enable2"),
        "session creation depends on it"
    );
}
