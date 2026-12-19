//! Minimal OpenXR runtime abstraction.
//!
//! Stage 2 needs three things from the runtime: an instance/system, a session
//! with a swapchain, and a per-frame event+state pump. Reproducing the whole
//! `openxr` crate API behind a trait would be enormous, so we model *only* what
//! the shim actually consumes. That keeps the trait small enough to mock — and
//! the mocks are what the unit tests drive.

use std::fmt;

/// Opaque runtime handle ids. Real values come from the OpenXR runtime; the
/// mocks use small integers so tests are readable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Handle(pub u64);

/// Subset of `XrResult` we distinguish. Anything else is a generic failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XrStatus {
    Success,
    SessionNotFocused,
    SessionLossPending,
    FunctionUnsupported,
    CallOrderInvalid,
    Other(i32),
}

impl XrStatus {
    pub fn is_ok(self) -> bool {
        matches!(self, XrStatus::Success)
    }
}

impl fmt::Display for XrStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            XrStatus::Success => write!(f, "XR_SUCCESS"),
            XrStatus::SessionNotFocused => write!(f, "XR_SESSION_NOT_FOCUSED"),
            XrStatus::SessionLossPending => write!(f, "XR_SESSION_LOSS_PENDING"),
            XrStatus::FunctionUnsupported => write!(f, "XR_ERROR_FUNCTION_UNSUPPORTED"),
            XrStatus::CallOrderInvalid => write!(f, "XR_ERROR_CALL_ORDER_INVALID"),
            XrStatus::Other(c) => write!(f, "XrResult({c})"),
        }
    }
}

/// Session lifecycle as Unity's state machine expects it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionState {
    #[default]
    Unknown,
    Idle,
    Ready,
    Synchronized,
    Visible,
    Focused,
    Stopping,
    Exiting,
    LossPending,
}

impl SessionState {
    /// Raw `XrSessionState` value used by `session_GetSessionState`.
    pub fn as_raw(self) -> i32 {
        match self {
            SessionState::Unknown => 0,
            SessionState::Idle => 1,
            SessionState::Ready => 2,
            SessionState::Synchronized => 3,
            SessionState::Visible => 4,
            SessionState::Focused => 5,
            SessionState::Stopping => 6,
            SessionState::Exiting => 7,
            SessionState::LossPending => 8,
        }
    }
}

/// Eye pose in app space. Quaternion is (x, y, z, w).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Pose {
    pub position: [f32; 3],
    pub orientation: [f32; 4],
}

impl Pose {
    pub const IDENTITY: Pose = Pose {
        position: [0.0, 0.0, 0.0],
        orientation: [0.0, 0.0, 0.0, 1.0],
    };

    /// Translation only, useful for headless tests.
    pub fn at(x: f32, y: f32, z: f32) -> Self {
        Pose {
            position: [x, y, z],
            ..Pose::IDENTITY
        }
    }
}

/// Per-view data needed to drive rendering.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ViewState {
    pub pose: Pose,
    /// Two half-angles per axis (left, right, up, down) for the fov.
    pub fov: [f32; 4],
    /// Must be true for the runtime to accept the submit.
    pub orientation_valid: bool,
    pub position_valid: bool,
}

/// What one `xrWaitFrame` produced.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FrameState {
    pub predicted_display_time: i64,
    pub predicted_display_period: i64,
    pub should_render: bool,
}

/// Kind of event surfaced to Unity through `PollEventRouter`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeEvent {
    SessionStateChanged(SessionState),
    InteractionProfileChanged,
    /// Generic extension event, identified by its `XrStructureType` raw value.
    Other(u32),
}

/// The slice of the runtime that the shim depends on.
///
/// Every method is fallible so tests can assert the shim *propagates* failures
/// instead of swallowing them.
pub trait OpenXrRuntime {
    fn create_instance(&mut self, app_name: &str, api_minor: u16) -> Result<Handle, XrStatus>;
    fn get_system(&mut self, instance: Handle) -> Result<Handle, XrStatus>;
    fn runtime_name(&self) -> &str;
    fn runtime_version(&self) -> u64;
    fn available_extensions(&self) -> Vec<String>;
    /// `None` means "the graphics API is not available"; the shim must report a
    /// readable error rather than creating a session.
    fn graphics_requirements(&mut self, system: Handle) -> Option<String>;

    fn create_session(&mut self, system: Handle) -> Result<Handle, XrStatus>;
    fn begin_session(&mut self, session: Handle) -> Result<(), XrStatus>;
    fn end_session(&mut self, session: Handle) -> Result<(), XrStatus>;
    fn destroy_session(&mut self, session: Handle) -> Result<(), XrStatus>;

    fn wait_frame(&mut self, session: Handle) -> Result<FrameState, XrStatus>;
    fn begin_frame(&mut self, session: Handle) -> Result<(), XrStatus>;
    /// `views.len()` is the view count the runtime must fill.
    fn locate_views(&mut self, session: Handle, views: &mut [ViewState]) -> Result<(), XrStatus>;
    fn end_frame(&mut self, session: Handle, should_render: bool) -> Result<(), XrStatus>;

    /// App-space pose plus predicted display time, as used by input/tracking.
    fn locate_app_space(&mut self, session: Handle) -> Result<(Pose, i64), XrStatus>;
    /// Non-blocking: returns at most one pending event.
    fn poll_event(&mut self, session: Handle) -> Option<RuntimeEvent>;
}
