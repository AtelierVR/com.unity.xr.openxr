//! `UnityOpenXRHands_*` — the native half of Unity's XR Hands OpenXR provider.
//!
//! On Linux `com.unity.xr.hands` ships no `libUnityOpenXRHands.so`, so the
//! provider cannot initialise and `XRHandSubsystem` never exists. The shim
//! exports the same C ABI and `install.sh` links `libUnityOpenXRHands.so` back
//! to the shim: the hand trackers must be created on the `XrSession` the shim
//! already owns, in the same reference space it reports every other pose in.
//!
//! The provider calls the `On*` hooks with Unity's own OpenXR handles. They are
//! ignored on purpose: this library reads the shim's live session instead.

use std::ffi::c_void;

use openxr as xr;

use crate::live;

const JOINT_COUNT: usize = xr::HAND_JOINT_COUNT;

/// `UnityEngine.Pose`
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct UnityPose {
    pub position: [f32; 3],
    pub rotation: [f32; 4],
}

/// `UnityEngine.XR.Hands.XRHandJoint` — `int`, `Pose`, `float`, two `Vector3`
/// velocities, then the tracking state.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct UnityHandJoint {
    pub id_and_handedness: i32,
    pub pose: UnityPose,
    pub radius: f32,
    pub linear_velocity: [f32; 3],
    pub angular_velocity: [f32; 3],
    pub tracking_state: i32,
}

const _: [(); 64] = [(); std::mem::size_of::<UnityHandJoint>()];
const _: [(); 28] = [(); std::mem::size_of::<UnityPose>()];

const TRACKING_RADIUS: i32 = 1 << 0;
const TRACKING_POSE: i32 = 1 << 1;
const RIGHT_HAND_BIT: i32 = 1 << 31;

const LEFT_ROOT_POSE: i32 = 1 << 0;
const LEFT_JOINTS: i32 = 1 << 1;
const RIGHT_ROOT_POSE: i32 = 1 << 2;
const RIGHT_JOINTS: i32 = 1 << 3;

/// Unity orders the joints `Wrist`, `Palm`, `ThumbMetacarpal`…`LittleTip`;
/// OpenXR orders `PALM`, `WRIST`, then the same fingers. Only the first two
/// indices differ.
fn source_index(index: usize) -> usize {
    match index {
        0 => 1,
        1 => 0,
        n => n,
    }
}

/// OpenXR right-handed pose to Unity left-handed pose, the same conversion
/// every other pose the shim hands to Unity gets: the hand skeleton lives in
/// the same space as the device poses and the rendered eyes.
fn unity_pose(location: &xr::HandJointLocation) -> UnityPose {
    UnityPose {
        position: [
            location.pose.position.x,
            location.pose.position.y,
            -location.pose.position.z,
        ],
        rotation: [
            -location.pose.orientation.x,
            -location.pose.orientation.y,
            location.pose.orientation.z,
            location.pose.orientation.w,
        ],
    }
}

fn is_located(location: &xr::HandJointLocation) -> bool {
    let flags = location.location_flags;
    flags.contains(xr::SpaceLocationFlags::POSITION_VALID)
        && flags.contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
}

// --- finger fan -------------------------------------------------------------

const WRIST: usize = 1;
const INDEX_METACARPAL: usize = 6;
const MIDDLE_METACARPAL: usize = 11;
const LITTLE_METACARPAL: usize = 21;

/// Knuckle (proximal joint) of each finger, index first.
const FINGER_FAN: [usize; 4] = [7, 12, 17, 22];

/// Narrowest fan a hand closes to, and the widest the shim ever asks for - the
/// fingers never cross.
const MIN_FAN: f32 = 2.0;
const MAX_FAN: f32 = 45.0;

/// Index-to-little bone angle SteamVR reports for a controller hand, measured
/// on an Index controller: with the fingers resting together on the grip and
/// with the hand spread. The runtime's fan runs backwards (and over a narrower
/// band than a real hand), so these two ends are what it takes to turn it back
/// around: they map onto the narrowest fan and the natural one.
const FAN_ON_GRIP: f32 = 46.0;
const FAN_FANNED: f32 = 22.0;

/// How much of the proximal bone has to lie in the palm plane for its direction
/// to be trusted: a curled finger points into the palm, where the projected
/// angle means nothing.
const STRAIGHT_ENOUGH: f32 = 0.35;

type Vec3 = [f32; 3];

fn sub(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn add(a: Vec3, b: Vec3) -> Vec3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn scale(a: Vec3, s: f32) -> Vec3 {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn dot(a: Vec3, b: Vec3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: Vec3, b: Vec3) -> Vec3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalise(v: Vec3) -> Option<Vec3> {
    let length = dot(v, v).sqrt();
    (length > 1e-9).then(|| scale(v, 1.0 / length))
}

fn project(v: Vec3, axis: Vec3) -> Vec3 {
    sub(v, scale(axis, dot(v, axis)))
}

/// Rotate `v` about `axis` (unit) by `angle` radians.
fn rotate(v: Vec3, axis: Vec3, angle: f32) -> Vec3 {
    let (sin, cos) = angle.sin_cos();
    add(
        add(scale(v, cos), scale(cross(axis, v), sin)),
        scale(axis, dot(axis, v) * (1.0 - cos)),
    )
}

fn quat_mul(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    let (ax, ay, az, aw) = (a[0], a[1], a[2], a[3]);
    let (bx, by, bz, bw) = (b[0], b[1], b[2], b[3]);
    [
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
        aw * bw - ax * bx - ay * by - az * bz,
    ]
}

fn position(location: &xr::HandJointLocation) -> Vec3 {
    let p = location.pose.position;
    [p.x, p.y, p.z]
}

/// Rotate a whole finger about `axis` through `origin`: the knuckle, then the
/// three joints below it, so the finger keeps its own curl.
fn rotate_finger(
    joints: &mut [xr::HandJointLocation; JOINT_COUNT],
    first: usize,
    origin: Vec3,
    axis: Vec3,
    angle: f32,
) {
    let (sin, cos) = (angle * 0.5).sin_cos();
    let spin = [axis[0] * sin, axis[1] * sin, axis[2] * sin, cos];
    for index in first..=(first + 3).min(JOINT_COUNT - 1) {
        let joint = &mut joints[index];
        let moved = add(origin, rotate(sub(position(joint), origin), axis, angle));
        joint.pose.position = xr::sys::Vector3f {
            x: moved[0],
            y: moved[1],
            z: moved[2],
        };
        let q = joint.pose.orientation;
        let spun = quat_mul(spin, [q.x, q.y, q.z, q.w]);
        joint.pose.orientation = xr::sys::Quaternionf {
            x: spun[0],
            y: spun[1],
            z: spun[2],
            w: spun[3],
        };
    }
}

/// Turn the finger fan of a controller-driven hand back around.
///
/// A controller has no abduction sensor: SteamVR's hand skeleton only curls its
/// fingers, and the fan the bones describe moves with that curl - against the
/// hand. Measured on an Index controller, the index-to-little bone angle is 43°
/// with the fingers resting on the grip and 23° with the hand fanned, so a
/// retarget that follows the fan closes the fingers exactly when the hand
/// spreads them.
///
/// The runtime's fan is mapped back onto a hand's range (`FAN_ON_GRIP` to
/// `MIN_FAN`, `FAN_FANNED` to the fan the knuckles - rigid in the palm - carry
/// on their own), and the correction is shared between the fingers by their
/// knuckle's place in that fan: the index and the little finger take the outer
/// share, the middle one none. A finger is only touched while its own bone lies
/// flat in the palm; a curled one has no lateral direction to speak of, so it
/// keeps exactly what the runtime reported - pointing the index leaves the
/// other fingers curled, never drags the index sideways.
pub fn normalise_finger_fan(joints: &mut [xr::HandJointLocation; JOINT_COUNT]) {
    let wrist = position(&joints[WRIST]);
    let index_meta = position(&joints[INDEX_METACARPAL]);
    let middle_meta = position(&joints[MIDDLE_METACARPAL]);
    let little_meta = position(&joints[LITTLE_METACARPAL]);

    // Palm frame from the metacarpals: they are rigid in the palm, unlike the
    // finger bones whose directions are exactly what is being replaced.
    let Some(normal) = normalise(cross(sub(index_meta, wrist), sub(little_meta, wrist))) else {
        return;
    };
    let Some(forward) = normalise(project(sub(middle_meta, wrist), normal)) else {
        return;
    };
    let Some(lateral) = normalise(project(sub(index_meta, little_meta), normal))
        .and_then(|lateral| normalise(project(lateral, forward)))
    else {
        return;
    };
    // A positive rotation about this axis turns `forward` towards `lateral` -
    // the index side - which is the direction the angles below grow in.
    let axis = cross(forward, lateral);

    let angle_of = |v: Vec3| -> f32 { dot(v, lateral).atan2(dot(v, forward)).to_degrees() };

    let mut seat = [0.0f32; 4];
    let mut measured = [0.0f32; 4];
    let mut flat = [false; 4];
    for (slot, knuckle) in FINGER_FAN.iter().enumerate() {
        let knuckle_pos = position(&joints[*knuckle]);
        let from_wrist = project(sub(knuckle_pos, wrist), axis);
        if dot(from_wrist, from_wrist) <= 1e-10 {
            return;
        }
        seat[slot] = angle_of(from_wrist);

        let bone = sub(position(&joints[knuckle + 1]), knuckle_pos);
        let in_plane = project(bone, axis);
        let squared = dot(in_plane, in_plane);
        if squared > 1e-10 {
            measured[slot] = angle_of(in_plane);
            flat[slot] = squared > STRAIGHT_ENOUGH * STRAIGHT_ENOUGH * dot(bone, bone);
        }
    }

    let seat_fan = seat[0] - seat[3];
    if seat_fan < 1.0 {
        return;
    }
    // No fan to read: a curled index or little finger says nothing about the
    // spread of the hand, so the fingers keep the directions they were given.
    if !(flat[0] && flat[3]) {
        return;
    }

    let fan = measured[0] - measured[3];
    let span = FAN_ON_GRIP - FAN_FANNED;
    let wanted = (MIN_FAN + (FAN_ON_GRIP - fan) / span * (seat_fan - MIN_FAN))
        .clamp(MIN_FAN, seat_fan.min(MAX_FAN));
    let correction = wanted - fan;
    if correction.abs() < 0.05 {
        return;
    }

    for (slot, knuckle) in FINGER_FAN.iter().enumerate() {
        if !flat[slot] {
            continue;
        }
        // Share of the fan this finger carries: +0.5ish for the index, 0 for
        // the middle finger, -0.5ish for the little one, so the index-to-little
        // difference moves by exactly `correction`.
        let share = (seat[slot] - seat[1]) / seat_fan;
        let delta = correction * share;
        if delta.abs() < 0.05 {
            continue;
        }
        rotate_finger(
            joints,
            *knuckle,
            position(&joints[*knuckle]),
            axis,
            delta.to_radians(),
        );
    }
}

/// Fill Unity's joint array and root pose for one hand.
///
/// # Safety
/// `joints` must point at `JOINT_COUNT` writable `UnityHandJoint` values and
/// `root` at one writable `UnityPose`.
unsafe fn write_hand(
    joints: *mut UnityHandJoint,
    root: *mut UnityPose,
    hand: usize,
    locations: &[xr::HandJointLocation; JOINT_COUNT],
) {
    let handedness = if hand == 1 { RIGHT_HAND_BIT } else { 0 };
    for index in 0..JOINT_COUNT {
        let location = &locations[source_index(index)];
        let located = is_located(location);
        let joint = UnityHandJoint {
            id_and_handedness: (index as i32 + 1) | handedness,
            pose: if located {
                unity_pose(location)
            } else {
                UnityPose::default()
            },
            radius: if located { location.radius } else { 0.0 },
            linear_velocity: [0.0; 3],
            angular_velocity: [0.0; 3],
            tracking_state: if located {
                TRACKING_POSE | TRACKING_RADIUS
            } else {
                0
            },
        };
        unsafe { joints.add(index).write(joint) };
        if index == 0 {
            unsafe { root.write(joint.pose) };
        }
    }
}

/// Bitmask of what was written, mirroring `XRHandSubsystem.UpdateSuccessFlags`.
unsafe fn update_hand(hand: usize, root: *mut UnityPose, joints: *mut UnityHandJoint) -> i32 {
    let (root_flag, joints_flag) = if hand == 1 {
        (RIGHT_ROOT_POSE, RIGHT_JOINTS)
    } else {
        (LEFT_ROOT_POSE, LEFT_JOINTS)
    };
    let Some(locations) = live::locate_hand_joints(hand) else {
        return 0;
    };
    if root.is_null() || joints.is_null() {
        return 0;
    }
    unsafe { write_hand(joints, root, hand, &locations) };
    root_flag | joints_flag
}

#[no_mangle]
pub extern "C" fn UnityOpenXRHands_OnSystemChange(_system: u64) {}

#[no_mangle]
pub extern "C" fn UnityOpenXRHands_OnInstanceCreate(
    _instance: u64,
    _get_instance_proc_addr: *const c_void,
) -> bool {
    true
}

#[no_mangle]
pub extern "C" fn UnityOpenXRHands_OnAppSpaceChange(_space: u64) {}

#[no_mangle]
pub extern "C" fn UnityOpenXRHands_OnSessionCreate(_session: u64) {}

#[no_mangle]
pub extern "C" fn UnityOpenXRHands_OnSessionDestroy(_session: u64) {}

#[no_mangle]
pub extern "C" fn UnityOpenXRHands_OnInstanceDestroy(_instance: u64) {}

#[no_mangle]
pub extern "C" fn UnityOpenXRHands_OnInstanceLossPending(_instance: u64) {}

#[no_mangle]
pub extern "C" fn UnityOpenXRHands_intercept_xrGetInstanceProcAddr(
    func: *const c_void,
) -> *const c_void {
    func
}

#[no_mangle]
pub extern "C" fn UnityOpenXRHands_RequestRestart() {}

#[no_mangle]
pub extern "C" fn UnityOpenXRHands_RegisterCreateHandTrackerCallback(_callback: *const c_void) {}

#[no_mangle]
pub extern "C" fn UnityOpenXRHands_RegisterHandTrackerLifecycleCallbacks(
    _created: *const c_void,
    _destroyed: *const c_void,
) {
}

#[no_mangle]
pub extern "C" fn UnityOpenXRHands_RegisterLocateHandJointsCallbacks(
    _before: *const c_void,
    _after: *const c_void,
) {
}

/// True when both hand trackers could be created. The provider calls this from
/// `GetHandLayout`, before it ever asks for joints.
#[no_mangle]
pub extern "C" fn UnityOpenXRHands_TryInitialize() -> bool {
    live::hand_tracking_available()
}

/// Trackers die with their session; nothing here outlives it.
#[no_mangle]
pub extern "C" fn UnityOpenXRHands_Destroy() {}

/// # Safety
/// The pointer arguments must be null or valid for the documented Unity
/// contract: `left_joints`/`right_joints` point at 26 `XRHandJoint` values.
#[no_mangle]
pub unsafe extern "C" fn UnityOpenXRHands_TryUpdateHands(
    _update_type: i32,
    left_root_pose: *mut UnityPose,
    left_hand_joints: *mut c_void,
    right_root_pose: *mut UnityPose,
    right_hand_joints: *mut c_void,
) -> i32 {
    let left = unsafe { update_hand(0, left_root_pose, left_hand_joints as *mut UnityHandJoint) };
    let right =
        unsafe { update_hand(1, right_root_pose, right_hand_joints as *mut UnityHandJoint) };
    left | right
}

/// Used by extensibility features to re-locate a single hand through a custom
/// structure chain. This shim has none, so it answers with the plain chain.
///
/// # Safety
/// Same contract as `UnityOpenXRHands_TryUpdateHands`, plus the chain
/// pointers, which are ignored.
#[no_mangle]
pub unsafe extern "C" fn UnityOpenXRHands_TryLocateHand(
    _update_type: i32,
    handedness: i32,
    _input_chain: *mut c_void,
    _output_chain: *mut c_void,
    root_pose: *mut UnityPose,
    hand_joints: *mut c_void,
) -> i32 {
    let hand = if handedness == 1 { 1 } else { 0 };
    unsafe { update_hand(hand, root_pose, hand_joints as *mut UnityHandJoint) }
}

/// No hand mesh is provided, so no authored mesh layout is detected.
#[no_mangle]
pub extern "C" fn UnityOpenXRHands_GetDetectedHandMeshLayout() -> i32 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joint(x: f32, y: f32, z: f32) -> xr::HandJointLocation {
        let mut location = xr::HandJointLocation::default();
        location.pose.position = xr::sys::Vector3f { x, y, z };
        location.pose.orientation = xr::sys::Quaternionf {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        };
        location.radius = 0.01;
        location
    }

    /// A right hand in the xy plane: wrist at the origin, fingers along +Y, the
    /// index on +X. `fan` splays the four fingers around `forward`.
    fn hand(fan: [f32; 4], curl: f32) -> [xr::HandJointLocation; JOINT_COUNT] {
        let mut joints = [xr::HandJointLocation::default(); JOINT_COUNT];
        joints[WRIST] = joint(0.0, 0.0, 0.0);
        joints[INDEX_METACARPAL] = joint(0.02, 0.09, 0.0);
        joints[MIDDLE_METACARPAL] = joint(0.0, 0.10, 0.0);
        joints[LITTLE_METACARPAL] = joint(-0.02, 0.08, 0.0);
        for (index, knuckle) in FINGER_FAN.iter().enumerate() {
            let knuckle = *knuckle;
            let angle = fan[index].to_radians();
            let (sin, cos) = angle.sin_cos();
            let origin = [
                if index == 0 {
                    0.02
                } else {
                    -0.025 * index as f32 + 0.02
                },
                0.10,
                0.0,
            ];
            let base = joint(origin[0], origin[1], origin[2]);
            let length = 0.04;
            let mut previous = origin;
            for step in 1..=3 {
                previous = [
                    previous[0] + sin * length,
                    previous[1] + cos * length * (1.0 - curl * 0.5 * step as f32),
                    previous[2] + curl * length * step as f32,
                ];
                joints[knuckle + step - 1] = joint(previous[0], previous[1], previous[2]);
            }
            joints[knuckle] = base;
        }
        joints
    }

    fn finger_angle(joints: &[xr::HandJointLocation; JOINT_COUNT], knuckle: usize) -> f32 {
        let bone = sub(position(&joints[knuckle + 1]), position(&joints[knuckle]));
        let normal = [0.0, 0.0, 1.0];
        let in_plane = project(bone, normal);
        dot(in_plane, [1.0, 0.0, 0.0])
            .atan2(dot(in_plane, [0.0, 1.0, 0.0]))
            .to_degrees()
    }

    /// Fan of the four fingers, index over little finger.
    fn fan_of(joints: &[xr::HandJointLocation; JOINT_COUNT]) -> f32 {
        finger_angle(joints, FINGER_FAN[0]) - finger_angle(joints, FINGER_FAN[3])
    }

    /// Fan the knuckles themselves describe: the fan the fingers keep when the
    /// runtime has nothing to say.
    fn seat_fan_of(joints: &[xr::HandJointLocation; JOINT_COUNT]) -> f32 {
        let seat = |knuckle: usize| {
            let offset = sub(position(&joints[knuckle]), position(&joints[WRIST]));
            offset[0].atan2(offset[1]).to_degrees()
        };
        seat(FINGER_FAN[0]) - seat(FINGER_FAN[3])
    }

    /// A hand whose fingers all lie flat in the palm, fanned to `fan`.
    fn fanned(fan: f32) -> [xr::HandJointLocation; JOINT_COUNT] {
        hand([fan * 0.5, fan * 0.125, -fan * 0.25, -fan * 0.5], 0.0)
    }

    /// Curl one finger into the palm: its bone points out of the palm plane.
    fn curl_finger(joints: &mut [xr::HandJointLocation; JOINT_COUNT], slot: usize) {
        let knuckle = FINGER_FAN[slot];
        let base = position(&joints[knuckle]);
        for step in 1..=3 {
            joints[knuckle + step - 1] = joint(
                base[0],
                base[1] + 0.01 * step as f32,
                base[2] + 0.03 * step as f32,
            );
        }
    }

    #[test]
    fn fingers_together_on_the_grip_close_the_hand() {
        // What the runtime reports with the fingers resting together on the
        // grip: the avatar hand has to close, not fan out.
        let mut joints = fanned(FAN_ON_GRIP);
        normalise_finger_fan(&mut joints);
        let fan = fan_of(&joints);
        assert!(
            (fan - MIN_FAN).abs() < 0.5,
            "fan {fan}, expected the shut clamp {MIN_FAN}"
        );
        assert!(fan < seat_fan_of(&joints), "the hand stayed fanned: {fan}");
    }

    #[test]
    fn a_spread_hand_fans_the_fingers() {
        // What the runtime reports with the hand spread: the avatar hand has to
        // fan out to the fan its knuckles carry.
        let mut joints = fanned(FAN_FANNED);
        let seat = seat_fan_of(&joints);
        normalise_finger_fan(&mut joints);
        let fan = fan_of(&joints);
        assert!(
            (fan - seat).abs() < 0.5,
            "fan {fan}, expected the seat {seat}"
        );
    }

    #[test]
    fn the_fan_grows_as_the_runtime_angle_shrinks() {
        // In between (and in the right direction): narrowing the runtime's fan
        // must widen the hand's, monotonically.
        let mut previous = f32::MIN;
        for runtime in [46.0, 42.0, 38.0, 34.0, 30.0, 26.0, 22.0] {
            let mut joints = fanned(runtime);
            normalise_finger_fan(&mut joints);
            let fan = fan_of(&joints);
            assert!(fan > previous, "runtime {runtime}: fan {fan} <= {previous}");
            previous = fan;
        }
    }

    #[test]
    fn the_index_and_little_finger_take_the_whole_correction() {
        // The correction is shared by the knuckle's place in the fan: the middle
        // finger does not move, the index and little move by opposite halves.
        // 24° is below the middle of the runtime's range, so the hand has to fan
        // out.
        let mut joints = fanned(24.0);
        let before: Vec<f32> = (0..4)
            .map(|slot| finger_angle(&joints, FINGER_FAN[slot]))
            .collect();
        normalise_finger_fan(&mut joints);
        let after: Vec<f32> = (0..4)
            .map(|slot| finger_angle(&joints, FINGER_FAN[slot]))
            .collect();
        assert!(
            (after[1] - before[1]).abs() < 0.05,
            "middle moved: {} -> {}",
            before[1],
            after[1]
        );
        assert!(
            after[0] > before[0],
            "index should widen: {} -> {}",
            before[0],
            after[0]
        );
        assert!(
            after[3] < before[3],
            "little should narrow: {} -> {}",
            before[3],
            after[3]
        );
        let before_fan = before[0] - before[3];
        let after_fan = after[0] - after[3];
        let expected = MIN_FAN
            + (FAN_ON_GRIP - before_fan) / (FAN_ON_GRIP - FAN_FANNED)
                * (seat_fan_of(&joints) - MIN_FAN);
        assert!(
            (after_fan - expected).abs() < 0.5,
            "fan {after_fan}, expected {expected}"
        );
    }

    #[test]
    fn pointing_the_index_leaves_it_alone() {
        // Index extended, the other fingers curled into the palm - the usual
        // pointing pose. A curled little finger carries no fan, so the index
        // must keep exactly the direction the runtime gave it.
        let mut joints = fanned(FAN_ON_GRIP);
        for slot in 1..4 {
            curl_finger(&mut joints, slot);
        }
        let before = finger_angle(&joints, FINGER_FAN[0]);
        normalise_finger_fan(&mut joints);
        let after = finger_angle(&joints, FINGER_FAN[0]);
        assert!(
            (after - before).abs() < 0.05,
            "the pointing index moved: {before} -> {after}"
        );
    }

    #[test]
    fn a_closed_fist_is_left_alone() {
        let mut joints = fanned(FAN_ON_GRIP);
        for slot in 0..4 {
            curl_finger(&mut joints, slot);
        }
        let before: Vec<Vec3> = (7..=25).map(|i| position(&joints[i])).collect();
        normalise_finger_fan(&mut joints);
        let after: Vec<Vec3> = (7..=25).map(|i| position(&joints[i])).collect();
        for (index, (a, b)) in before.iter().zip(after.iter()).enumerate() {
            assert!(
                (0..3).all(|k| (a[k] - b[k]).abs() < 1e-6),
                "joint {} moved: {a:?} -> {b:?}",
                index + 7
            );
        }
    }

    #[test]
    fn the_fingers_never_cross() {
        // Even a nonsense runtime angle is clamped to a fan a hand can hold.
        for runtime in [-30.0, 5.0, 70.0, 120.0] {
            let mut joints = fanned(runtime);
            normalise_finger_fan(&mut joints);
            let fan = fan_of(&joints);
            let seat = seat_fan_of(&joints);
            assert!(fan >= MIN_FAN - 0.5, "runtime {runtime}: fan {fan}");
            assert!(
                fan <= seat + 0.5,
                "runtime {runtime}: fan {fan} > seat {seat}"
            );
            assert!(
                finger_angle(&joints, FINGER_FAN[0]) > finger_angle(&joints, FINGER_FAN[3]),
                "runtime {runtime}: the fingers crossed"
            );
        }
    }

    #[test]
    fn curl_is_kept() {
        let mut joints = hand([40.0, 20.0, 0.0, -5.0], 0.6);
        let before: Vec<f32> = (7..=10).map(|i| position(&joints[i])[2]).collect();
        normalise_finger_fan(&mut joints);
        // The out-of-palm spread of the chain must not change: only the fan does.
        let after: Vec<f32> = (7..=10).map(|i| position(&joints[i])[2]).collect();
        let drop_before = before[3] - before[0];
        let drop_after = after[3] - after[0];
        assert!(
            (drop_before - drop_after).abs() < 1e-3,
            "{drop_before} vs {drop_after}"
        );
    }

    #[test]
    fn a_degenerate_hand_is_left_alone() {
        let mut joints = [xr::HandJointLocation::default(); JOINT_COUNT];
        normalise_finger_fan(&mut joints);
    }
}
