//! Latest input data, published by the OpenXR side and consumed by the Unity
//! input provider.
//!
//! The two halves run on different threads and at different times: OpenXR
//! poses are read on the graphics thread while `updateDeviceState` is called by
//! Unity's input thread. A tiny mutex-protected snapshot keeps them decoupled,
//! which is exactly how Unity's own OpenXR plugin does it.

use std::sync::Mutex;

/// One tracked controller.
#[derive(Clone, Copy, Debug)]
pub struct HandState {
    /// Pose is valid this frame (the runtime is tracking the device).
    pub tracked: bool,
    /// Position in the app reference space (metres).
    pub position: [f32; 3],
    /// Orientation in the app reference space (x, y, z, w).
    pub rotation: [f32; 4],
    /// `trigger` value, 0..1.
    pub trigger: f32,
    /// `trigger` clicked or pulled past the press threshold.
    pub trigger_button: bool,
    /// `grip` (squeeze) value, 0..1.
    pub grip: f32,
    /// `grip` clicked or pulled past the press threshold.
    pub grip_button: bool,
    /// Main face button (A on the right hand, X on the left).
    pub primary: bool,
    /// Main face button touched (capacitive).
    pub primary_touch: bool,
    /// Secondary face button (B on the right hand, Y on the left).
    pub secondary: bool,
    /// Secondary face button touched (capacitive).
    pub secondary_touch: bool,
    /// Primary thumbstick/trackpad axis, in the range -1..1.
    pub joystick: [f32; 2],
    /// Primary thumbstick/trackpad clicked.
    pub joystick_click: bool,
    /// Primary thumbstick/trackpad touched.
    pub joystick_touch: bool,
    /// Secondary thumbstick/trackpad axis, in the range -1..1.
    pub secondary_joystick: [f32; 2],
    /// Secondary thumbstick/trackpad clicked.
    pub secondary_joystick_click: bool,
    /// Secondary thumbstick/trackpad touched.
    pub secondary_joystick_touch: bool,
    /// Thumb rests on the controller (thumbrest or stick touch).
    pub thumbrest: bool,
    /// Menu button pressed.
    pub menu: bool,
    /// User is holding/interacting with the device.
    pub user_presence: bool,
    /// Device is connected to the runtime at all.
    pub connected: bool,
}

impl HandState {
    const fn idle() -> Self {
        HandState {
            tracked: false,
            position: [0.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            trigger: 0.0,
            trigger_button: false,
            grip: 0.0,
            grip_button: false,
            primary: false,
            primary_touch: false,
            secondary: false,
            secondary_touch: false,
            joystick: [0.0; 2],
            joystick_click: false,
            joystick_touch: false,
            secondary_joystick: [0.0; 2],
            secondary_joystick_click: false,
            secondary_joystick_touch: false,
            thumbrest: false,
            menu: false,
            user_presence: false,
            connected: false,
        }
    }
}

impl Default for HandState {
    fn default() -> Self {
        Self::idle()
    }
}

/// Everything the provider needs for one frame.
#[derive(Clone, Copy, Debug)]
pub struct Snapshot {
    pub head_tracked: bool,
    pub head_position: [f32; 3],
    pub head_rotation: [f32; 4],
    pub left: HandState,
    pub right: HandState,
}

impl Snapshot {
    const fn idle() -> Self {
        Snapshot {
            head_tracked: false,
            head_position: [0.0; 3],
            head_rotation: [0.0, 0.0, 0.0, 1.0],
            left: HandState::idle(),
            right: HandState::idle(),
        }
    }
}

impl Default for Snapshot {
    fn default() -> Self {
        Self::idle()
    }
}

static SNAPSHOT: Mutex<Snapshot> = Mutex::new(Snapshot::idle());

/// Publish the data gathered from OpenXR.
pub fn publish(snapshot: Snapshot) {
    *SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner()) = snapshot;
}

/// Read the latest snapshot. Cheap: three poses plus a few scalars.
pub fn get() -> Snapshot {
    *SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Mark both hands disconnected (session ended).
pub fn clear_hands() {
    let mut snap = SNAPSHOT.lock().unwrap_or_else(|e| e.into_inner());
    snap.left.connected = false;
    snap.right.connected = false;
    snap.head_tracked = false;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_then_get_round_trips() {
        let mut snap = Snapshot::default();
        snap.head_tracked = true;
        snap.head_position = [1.0, 2.0, 3.0];
        snap.left.connected = true;
        snap.left.trigger = 0.5;
        snap.left.trigger_button = true;
        snap.left.grip = 0.75;
        snap.left.grip_button = true;
        snap.left.secondary = true;
        snap.left.menu = true;
        snap.left.joystick = [0.25, -0.75];
        snap.left.joystick_click = true;
        publish(snap);

        let got = get();
        assert!(got.head_tracked);
        assert_eq!(got.head_position, [1.0, 2.0, 3.0]);
        assert!(got.left.connected);
        assert!((got.left.trigger - 0.5).abs() < f32::EPSILON);
        assert!(got.left.trigger_button);
        assert!(got.left.grip_button);
        assert!(got.left.secondary);
        assert!(got.left.menu);
        assert!(got.left.joystick_click);
        assert_eq!(got.left.joystick, [0.25, -0.75]);
    }

    #[test]
    fn default_snapshot_is_neutral() {
        let snap = Snapshot::default();
        assert!(!snap.head_tracked);
        assert_eq!(snap.left.rotation, [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(snap.right.rotation, [0.0, 0.0, 0.0, 1.0]);
        assert!(!snap.left.trigger_button);
        assert!(!snap.right.connected);
    }

    #[test]
    fn clear_hands_disconnects_but_keeps_the_head_pose() {
        let mut snap = Snapshot::default();
        snap.left.connected = true;
        snap.right.connected = true;
        snap.head_tracked = true;
        snap.head_position = [0.0, 1.7, 0.0];
        publish(snap);
        clear_hands();

        let got = get();
        assert!(!got.left.connected);
        assert!(!got.right.connected);
        assert_eq!(got.head_position, [0.0, 1.7, 0.0]);
    }
}
