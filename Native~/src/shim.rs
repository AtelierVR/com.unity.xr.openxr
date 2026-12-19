//! Unity-facing state machine, driven through an [`OpenXrRuntime`].
//!
//! This module contains **all** the logic of the shim and none of the FFI, so
//! every Unity contract can be unit-tested against a mock runtime:
//!
//! - `session_*` lifecycle and the `NativeEvent` emissions Unity expects
//! - frame loop ordering (`wait → begin → locate → end`) and view pose data
//! - event pumping into `PollEventRouter`
//! - controller / tracker tracking data (`locate_app_space`)

use std::collections::VecDeque;

use crate::runtime::{FrameState, Handle, OpenXrRuntime, Pose, RuntimeEvent, SessionState, ViewState};
use crate::state::NativeEvent;

/// Event + payload exactly as Unity's `ReceiveNativeEventDelegate` receives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnityEvent {
    pub event: NativeEvent,
    pub payload: u64,
}

/// Result of one `PumpMessageLoop` pass.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PumpOutcome {
    /// Events routed to `PollEventRouter`.
    pub polled: Vec<RuntimeEvent>,
    /// Events routed to Unity's `ReceiveNativeEvent`.
    pub unity: Vec<UnityEvent>,
    /// Set when the runtime reported a state change.
    pub state_changed: Option<SessionState>,
}

#[derive(Debug)]
pub struct Shim<const VIEWS: usize = 2> {
    instance: Option<Handle>,
    system: Option<Handle>,
    session: Option<Handle>,
    /// Public so tests can assert directly.
    pub state: SessionState,
    pub last_error: Option<String>,
    frame_pending: bool,
    /// `should_render` of the frame currently in flight (set by populate).
    last_should_render: bool,
    predicted_display_time: i64,
    pub views: [ViewState; VIEWS],
    queued: VecDeque<UnityEvent>,
}

impl<const VIEWS: usize> Shim<VIEWS> {
    pub fn new() -> Self {
        Self {
            instance: None,
            system: None,
            session: None,
            state: SessionState::Unknown,
            last_error: None,
            frame_pending: false,
            last_should_render: true,
            predicted_display_time: 0,
            views: [ViewState::default(); VIEWS],
            queued: VecDeque::new(),
        }
    }
}

impl<const VIEWS: usize> Default for Shim<VIEWS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const VIEWS: usize> Shim<VIEWS> {
    pub fn instance(&self) -> Option<Handle> {
        self.instance
    }

    pub fn system(&self) -> Option<Handle> {
        self.system
    }

    pub fn session(&self) -> Option<Handle> {
        self.session
    }

    pub fn predicted_display_time(&self) -> i64 {
        self.predicted_display_time
    }

    /// True once the runtime reports the session as focused.
    pub fn is_render_ready(&self) -> bool {
        matches!(self.state, SessionState::Focused)
    }

    /// Raw `XrSessionState` for diagnostics.
    /// Last `xrWaitFrame` render hint.
    pub fn should_render(&self) -> bool {
        self.last_should_render
    }

    pub fn state_raw(&self) -> i32 {
        self.state.as_raw()
    }

    fn fail(&mut self, msg: impl Into<String>) -> bool {
        self.last_error = Some(msg.into());
        false
    }

    fn emit(&mut self, event: NativeEvent, payload: u64) {
        self.queued.push_back(UnityEvent { event, payload });
    }

    /// Drain pending `NativeEvent`s for the FFI layer to deliver.
    pub fn drain_events(&mut self) -> Vec<UnityEvent> {
        self.queued.drain(..).collect()
    }

    /// `session_RequestExitSession`.
    pub fn emit_request_exit(&mut self) {
        self.emit(NativeEvent::XrRequestRestartLoop, 0);
    }

    /// `session_InitializeSession`.
    pub fn initialize(&mut self, rt: &mut dyn OpenXrRuntime, app_name: &str) -> bool {
        if self.instance.is_some() {
            return true;
        }
        match rt.create_instance(app_name, 0) {
            Ok(h) => {
                self.instance = Some(h);
                self.emit(NativeEvent::XrInstanceChanged, h.0);
                self.last_error = None;
                true
            }
            Err(e) => self.fail(format!("xrCreateInstance failed: {e}")),
        }
    }

    /// `session_GetSystem`.
    pub fn get_system(&mut self, rt: &mut dyn OpenXrRuntime) -> bool {
        let Some(instance) = self.instance else {
            return self.fail("xrGetSystem before xrCreateInstance");
        };
        match rt.get_system(instance) {
            Ok(sys) => {
                self.system = Some(sys);
                self.emit(NativeEvent::XrSystemIdChanged, sys.0);
                true
            }
            Err(e) => self.fail(format!("xrGetSystem failed: {e}")),
        }
    }

    /// `session_CreateSessionIfNeeded`.
    ///
    /// Order matters: instance → system → graphics requirements → session.
    /// Unity relies on the graphics check to surface an actionable error.
    pub fn create_session_if_needed(&mut self, rt: &mut dyn OpenXrRuntime) -> bool {
        if self.session.is_some() {
            return true;
        }
        if self.instance.is_none() && !self.initialize(rt, "Unity") {
            return false;
        }
        if self.system.is_none() && !self.get_system(rt) {
            return false;
        }
        let system = self.system.expect("system checked above");

        if let Some(reason) = rt.graphics_requirements(system) {
            return self.fail(format!("graphics binding unavailable: {reason}"));
        }

        match rt.create_session(system) {
            Ok(s) => {
                self.session = Some(s);
                self.state = SessionState::Idle;
                self.emit(NativeEvent::XrSessionChanged, s.0);
                self.last_error = None;
                true
            }
            Err(e) => self.fail(format!("xrCreateSession failed: {e}")),
        }
    }

    pub fn begin_session(&mut self, rt: &mut dyn OpenXrRuntime) -> bool {
        let Some(session) = self.session else {
            return self.fail("xrBeginSession without session");
        };
        match rt.begin_session(session) {
            Ok(()) => {
                self.state = SessionState::Synchronized;
                self.emit(NativeEvent::XrBeginSession, 0);
                self.emit(NativeEvent::XrSessionStateChanged, self.state.as_raw() as u64);
                true
            }
            Err(e) => self.fail(format!("xrBeginSession failed: {e}")),
        }
    }

    pub fn end_session(&mut self, rt: &mut dyn OpenXrRuntime) -> bool {
        let Some(session) = self.session else {
            return false;
        };
        match rt.end_session(session) {
            Ok(()) => {
                self.state = SessionState::Stopping;
                self.emit(NativeEvent::XrEndSession, 0);
                true
            }
            Err(e) => self.fail(format!("xrEndSession failed: {e}")),
        }
    }

    pub fn destroy_session(&mut self, rt: &mut dyn OpenXrRuntime) -> bool {
        let Some(session) = self.session else {
            return true;
        };
        let ok = rt.destroy_session(session).is_ok();
        self.session = None;
        self.state = SessionState::Unknown;
        self.emit(NativeEvent::XrDestroySession, 0);
        ok
    }

    /// One full frame: `wait → begin → locate → end`.
    ///
    /// Returns `false` (and fills `last_error`) as soon as a step fails; Unity
    /// then shows the reason instead of rendering a stale frame.
    pub fn render_frame(&mut self, rt: &mut dyn OpenXrRuntime) -> bool {
        let Some(session) = self.session else {
            return self.fail("frame loop without session");
        };

        let fs: FrameState = match rt.wait_frame(session) {
            Ok(fs) => fs,
            Err(e) => return self.fail(format!("xrWaitFrame failed: {e}")),
        };
        self.predicted_display_time = fs.predicted_display_time;
        self.frame_pending = true;

        if let Err(e) = rt.begin_frame(session) {
            self.frame_pending = false;
            return self.fail(format!("xrBeginFrame failed: {e}"));
        }

        if let Err(e) = rt.locate_views(session, &mut self.views) {
            self.frame_pending = false;
            return self.fail(format!("xrLocateViews failed: {e}"));
        }

        if let Err(e) = rt.end_frame(session, fs.should_render) {
            self.frame_pending = false;
            return self.fail(format!("xrEndFrame failed: {e}"));
        }

        self.frame_pending = false;
        true
    }

    /// First half of a frame for the Unity graphics-thread callback:
    /// `wait → begin → locate`.
    ///
    /// Unity renders between this and [`Self::submit_frame`].
    pub fn populate_frame(&mut self, rt: &mut dyn OpenXrRuntime) -> bool {
        let Some(session) = self.session else {
            return self.fail("frame loop without session");
        };

        let fs: FrameState = match rt.wait_frame(session) {
            Ok(fs) => fs,
            Err(e) => return self.fail(format!("xrWaitFrame failed: {e}")),
        };
        self.predicted_display_time = fs.predicted_display_time;
        self.last_should_render = fs.should_render;
        self.frame_pending = true;

        if let Err(e) = rt.begin_frame(session) {
            self.frame_pending = false;
            return self.fail(format!("xrBeginFrame failed: {e}"));
        }

        if let Err(e) = rt.locate_views(session, &mut self.views) {
            self.frame_pending = false;
            return self.fail(format!("xrLocateViews failed: {e}"));
        }

        true
    }

    /// Second half of a frame: `end` (blit + submit + release).
    pub fn submit_frame(&mut self, rt: &mut dyn OpenXrRuntime) -> bool {
        let Some(session) = self.session else {
            return self.fail("frame submit without session");
        };
        if !self.frame_pending {
            return true;
        }
        // The runtime only accepts a composition layer once it actually wants
        // content. `shouldRender` is the authoritative hint, but SteamVR keeps
        // it `false` for a frame or two after the session reaches VISIBLE, so
        // the session state is folded in: from VISIBLE (4) onwards the runtime
        // is compositing this app and a layer is expected.
        let wants_layers = self.last_should_render || self.state.as_raw() >= 4;
        let result = rt.end_frame(session, wants_layers);
        self.frame_pending = false;
        match result {
            Ok(()) => true,
            Err(e) => self.fail(format!("xrEndFrame failed: {e}")),
        }
    }

    /// App-space pose used for controllers and trackers.
    pub fn locate_app_space(&mut self, rt: &mut dyn OpenXrRuntime) -> Option<(Pose, i64)> {
        let session = self.session?;
        match rt.locate_app_space(session) {
            Ok(v) => Some(v),
            Err(e) => {
                self.last_error = Some(format!("xrLocateSpace(app) failed: {e}"));
                None
            }
        }
    }

    /// `messagepump_PumpMessageLoop`: drain runtime events, map them to Unity.
    pub fn pump(&mut self, rt: &mut dyn OpenXrRuntime) -> PumpOutcome {
        let mut out = PumpOutcome::default();
        let Some(session) = self.session else {
            return out;
        };

        while let Some(ev) = rt.poll_event(session) {
            if let RuntimeEvent::SessionStateChanged(next) = &ev {
                let next = *next;
                self.state = next;
                out.state_changed = Some(next);
                out.unity.push(UnityEvent {
                    event: NativeEvent::XrSessionStateChanged,
                    payload: next.as_raw() as u64,
                });
                if let Some(unity_ev) = unity_state_event(next) {
                    out.unity.push(UnityEvent {
                        event: unity_ev,
                        payload: 0,
                    });
                }
            }
            out.polled.push(ev);
        }
        out
    }
}

/// Unity expects dedicated `NativeEvent`s for individual session states (see
/// `OpenXRFeature.NativeEvent`). This is the mapping used by the C++ plugin.
pub fn unity_state_event(state: SessionState) -> Option<NativeEvent> {
    Some(match state {
        SessionState::Idle => NativeEvent::XrIdle,
        SessionState::Ready => NativeEvent::XrReady,
        SessionState::Synchronized => NativeEvent::XrSynchronized,
        SessionState::Visible => NativeEvent::XrVisible,
        SessionState::Focused => NativeEvent::XrFocused,
        SessionState::Stopping => NativeEvent::XrStopping,
        SessionState::Exiting => NativeEvent::XrExiting,
        SessionState::LossPending => NativeEvent::XrLossPending,
        SessionState::Unknown => return None,
    })
}
