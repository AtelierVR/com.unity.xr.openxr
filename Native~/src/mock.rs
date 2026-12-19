//! Deterministic mock runtime used by the test suite.
//!
//! It models the pieces Unity actually interacts with:
//!
//! - session lifecycle with the real state progression Unity polls for
//! - a frame loop whose ordering is *recorded* so tests can assert
//!   `wait → begin → locate → end` instead of just the final boolean
//! - controller / tracker poses injected through a small device table
//! - a scripted event queue (session state changes, interaction profile
//!   changes, extension events)

use std::collections::VecDeque;

use crate::runtime::{FrameState, Handle, OpenXrRuntime, Pose, RuntimeEvent, SessionState, ViewState, XrStatus};

/// A tracked device as Unity's `XRInputs` sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct MockDevice {
    pub name: String,
    /// Left = true, right = false. Trackers and the HMD are `None`.
    pub is_left_hand: Option<bool>,
    pub is_tracker: bool,
    /// The HMD itself; `None` for hands and trackers.
    pub is_headset: bool,
    pub pose: Pose,
    pub active: bool,
}

impl MockDevice {
    pub fn controller(name: &str, left: bool, pose: Pose) -> Self {
        MockDevice {
            name: name.into(),
            is_left_hand: Some(left),
            is_tracker: false,
            is_headset: false,
            pose,
            active: true,
        }
    }

    pub fn headset(name: &str, pose: Pose) -> Self {
        MockDevice {
            name: name.into(),
            is_left_hand: None,
            is_tracker: false,
            is_headset: true,
            pose,
            active: true,
        }
    }

    pub fn tracker(name: &str, pose: Pose) -> Self {
        MockDevice {
            name: name.into(),
            is_left_hand: None,
            is_tracker: true,
            is_headset: false,
            pose,
            active: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameStep {
    Wait,
    Begin,
    Locate,
    End,
}

#[derive(Default)]
pub struct MockRuntime {
    pub devices: Vec<MockDevice>,
    pub events: VecDeque<RuntimeEvent>,
    /// Records the exact order of frame-loop calls.
    pub frame_log: Vec<FrameStep>,
    /// Extensions advertised to Unity.
    pub extensions: Vec<String>,
    /// When set, `graphics_requirements` reports the reason and session
    /// creation must not even be attempted.
    pub graphics_error: Option<String>,

    pub frames: u32,
    pub should_render: bool,
    /// Injected failure, by method name, for error-propagation tests.
    pub fail_on: Option<&'static str>,

    session_open: bool,
}

impl MockRuntime {
    pub fn new() -> Self {
        Self {
            extensions: vec![
                "XR_KHR_vulkan_enable2".into(),
                "XR_KHR_composition_layer_depth".into(),
            ],
            should_render: true,
            ..Self::default()
        }
    }

    /// Headset + two controllers + one FBT tracker, i.e. a realistic Nox setup.
    pub fn with_default_devices() -> Self {
        let mut rt = Self::new();
        rt.devices.push(MockDevice::headset(
            "headset",
            Pose::at(0.0, 1.6, 0.0),
        ));
        rt.devices.push(MockDevice::controller(
            "left_hand",
            true,
            Pose::at(-0.2, 1.2, -0.3),
        ));
        rt.devices.push(MockDevice::controller(
            "right_hand",
            false,
            Pose::at(0.2, 1.2, -0.3),
        ));
        rt.devices.push(MockDevice::tracker("waist", Pose::at(0.0, 1.0, 0.0)));
        rt
    }

    pub fn push_event(&mut self, ev: RuntimeEvent) {
        self.events.push_back(ev);
    }

    pub fn controllers(&self) -> impl Iterator<Item = &MockDevice> {
        self.devices
            .iter()
            .filter(|d| !d.is_tracker && !d.is_headset && d.is_left_hand.is_some())
    }

    pub fn trackers(&self) -> impl Iterator<Item = &MockDevice> {
        self.devices.iter().filter(|d| d.is_tracker)
    }

    pub fn left(&self) -> Option<&MockDevice> {
        self.devices
            .iter()
            .find(|d| d.is_left_hand == Some(true) && !d.is_tracker)
    }

    pub fn headset(&self) -> Option<&MockDevice> {
        self.devices.iter().find(|d| d.is_headset && d.active)
    }

    fn check(&self, method: &str) -> Result<(), XrStatus> {
        if self.fail_on == Some(method) {
            Err(XrStatus::Other(-1))
        } else {
            Ok(())
        }
    }
}

impl OpenXrRuntime for MockRuntime {
    fn create_instance(&mut self, _app_name: &str, _api_minor: u16) -> Result<Handle, XrStatus> {
        self.check("create_instance")?;
        Ok(Handle(1))
    }

    fn get_system(&mut self, _instance: Handle) -> Result<Handle, XrStatus> {
        self.check("get_system")?;
        Ok(Handle(2))
    }

    fn runtime_name(&self) -> &str {
        "MockRuntime"
    }

    fn runtime_version(&self) -> u64 {
        0x0001_0000
    }

    fn available_extensions(&self) -> Vec<String> {
        self.extensions.clone()
    }

    fn graphics_requirements(&mut self, _system: Handle) -> Option<String> {
        self.graphics_error.clone()
    }

    fn create_session(&mut self, _system: Handle) -> Result<Handle, XrStatus> {
        self.check("create_session")?;
        if self.graphics_error.is_some() {
            return Err(XrStatus::CallOrderInvalid);
        }
        self.session_open = true;
        Ok(Handle(3))
    }

    fn begin_session(&mut self, _session: Handle) -> Result<(), XrStatus> {
        self.check("begin_session")
    }

    fn end_session(&mut self, _session: Handle) -> Result<(), XrStatus> {
        self.check("end_session")
    }

    fn destroy_session(&mut self, _session: Handle) -> Result<(), XrStatus> {
        self.session_open = false;
        self.check("destroy_session")
    }

    fn wait_frame(&mut self, _session: Handle) -> Result<FrameState, XrStatus> {
        self.check("wait_frame")?;
        self.frame_log.push(FrameStep::Wait);
        self.frames += 1;
        Ok(FrameState {
            predicted_display_time: 1_000 * self.frames as i64,
            predicted_display_period: 11_111_111,
            should_render: self.should_render,
        })
    }

    fn begin_frame(&mut self, _session: Handle) -> Result<(), XrStatus> {
        self.check("begin_frame")?;
        self.frame_log.push(FrameStep::Begin);
        Ok(())
    }

    fn locate_views(&mut self, _session: Handle, views: &mut [ViewState]) -> Result<(), XrStatus> {
        self.check("locate_views")?;
        self.frame_log.push(FrameStep::Locate);
        // Stereo: left eye then right eye, 64 mm IPD.
        for (i, v) in views.iter_mut().enumerate() {
            let eye = if i == 0 { -1.0 } else { 1.0 };
            v.pose = Pose::at(eye * 0.032, 1.6, 0.0);
            v.fov = [-0.8, 0.8, 0.8, -0.8];
            v.orientation_valid = true;
            v.position_valid = true;
        }
        Ok(())
    }

    fn end_frame(&mut self, _session: Handle, _should_render: bool) -> Result<(), XrStatus> {
        self.check("end_frame")?;
        self.frame_log.push(FrameStep::End);
        Ok(())
    }

    fn locate_app_space(&mut self, _session: Handle) -> Result<(Pose, i64), XrStatus> {
        self.check("locate_app_space")?;
        let head = self
            .headset()
            .map(|d| d.pose)
            .unwrap_or(Pose::IDENTITY);
        Ok((head, 1_000 * self.frames as i64))
    }

    fn poll_event(&mut self, _session: Handle) -> Option<RuntimeEvent> {
        self.events.pop_front()
    }
}

/// Convenience: a session-ready shim plus its runtime.
pub fn ready_shim() -> (crate::shim::Shim<2>, MockRuntime) {
    let mut rt = MockRuntime::with_default_devices();
    let mut shim = crate::shim::Shim::<2>::new();
    assert!(shim.initialize(&mut rt, "Tests"));
    assert!(shim.get_system(&mut rt));
    assert!(shim.create_session_if_needed(&mut rt));
    assert!(shim.begin_session(&mut rt));
    (shim, rt)
}

/// Silences the "unused" warning for `SessionState` in tests that only use it
/// through the mock's event queue.
pub fn state_event(s: SessionState) -> RuntimeEvent {
    RuntimeEvent::SessionStateChanged(s)
}
