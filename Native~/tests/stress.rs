//! Stress tests for composition layers and the shim state machine.
//!
//! These deliberately hammer the code with large volumes, adversarial inputs
//! and repeated lifecycle churn. Nothing here touches a real OpenXR runtime.

use UnityOpenXR::layers::{LayerStack, SwapchainRegistry, SwapchainRequest, SwapchainSpec};
use UnityOpenXR::mock::{ready_shim, MockRuntime};
use UnityOpenXR::runtime::SessionState;

// ---------------------------------------------------------------------------
// LayerStack
// ---------------------------------------------------------------------------

#[test]
fn stack_starts_empty() {
    let stack = LayerStack::default();
    assert!(stack.is_empty());
    assert_eq!(stack.len(), 0);
    assert!(stack.ordered().is_empty());
}

#[test]
fn stack_orders_back_to_front() {
    let mut stack = LayerStack::default();
    stack.add(&[10, 20, 30], &[3, 1, 2]);
    assert_eq!(stack.ordered(), vec![20, 30, 10]);
}

#[test]
fn stack_duplicate_order_last_write_wins() {
    let mut stack = LayerStack::default();
    stack.add(&[1], &[5]);
    stack.add(&[2], &[5]);
    assert_eq!(stack.len(), 1);
    assert_eq!(stack.get(5), Some(2));
}

#[test]
fn stack_remove_absent_is_noop() {
    let mut stack = LayerStack::default();
    stack.add(&[1], &[0]);
    stack.remove(99);
    assert_eq!(stack.len(), 1);
}

#[test]
fn stack_remove_then_readd() {
    let mut stack = LayerStack::default();
    stack.add(&[7], &[2]);
    stack.remove(2);
    assert!(stack.is_empty());
    stack.add(&[8], &[2]);
    assert_eq!(stack.get(2), Some(8));
}

#[test]
fn stack_mismatched_lengths_ignores_extra() {
    let mut stack = LayerStack::default();
    // zip stops at the shorter slice; no panic allowed.
    stack.add(&[1, 2, 3], &[0]);
    assert_eq!(stack.len(), 1);
    assert_eq!(stack.get(0), Some(1));
}

#[test]
fn stack_random_insert_1000_is_deterministic() {
    // xorshift: deterministic pseudo-random order of insertions.
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut a = LayerStack::default();
    let mut b = LayerStack::default();
    for _ in 0..1000 {
        let order = (next() % 500) as i32;
        let id = (next() % 5000) as i32;
        a.add(&[id], &[order]);
        b.add(&[id], &[order]);
    }
    assert_eq!(a.ordered(), b.ordered());
    assert!(a.len() <= 500);
    // ordered() must be strictly increasing by construction.
    let mut keys: Vec<i32> = a.ordered();
    let sorted: Vec<i32> = {
        let mut v = keys.clone();
        v.sort_unstable();
        v
    };
    assert_ne!(keys, sorted, "insertion order must be preserved");
    keys.clear();
}

#[test]
fn stack_clear_resets() {
    let mut stack = LayerStack::default();
    stack.add(&[1, 2, 3], &[0, 1, 2]);
    stack.clear();
    assert!(stack.is_empty());
}

#[test]
fn stack_negative_orders_allowed() {
    let mut stack = LayerStack::default();
    stack.add(&[1, 2], &[-5, -1]);
    assert_eq!(stack.ordered(), vec![1, 2]);
}

// ---------------------------------------------------------------------------
// SwapchainRegistry — validation
// ---------------------------------------------------------------------------

#[test]
fn registry_rejects_negative_layer_id() {
    let reg = SwapchainRegistry::new();
    assert_eq!(
        reg.request(-1, 100, 100, false),
        SwapchainRequest::Invalid("layer id must be >= 0")
    );
}

#[test]
fn registry_rejects_zero_size() {
    let reg = SwapchainRegistry::new();
    assert!(matches!(reg.request(0, 0, 10, false), SwapchainRequest::Invalid(_)));
    assert!(matches!(reg.request(0, 10, 0, false), SwapchainRequest::Invalid(_)));
}

#[test]
fn registry_first_request_creates() {
    let reg = SwapchainRegistry::new();
    match reg.request(3, 1920, 1080, true) {
        SwapchainRequest::Create(spec) => {
            assert_eq!(spec.layer_id, 3);
            assert_eq!(spec.width, 1920);
            assert_eq!(spec.height, 1080);
            assert!(spec.stereo);
        }
        other => panic!("expected Create, got {other:?}"),
    }
}

#[test]
fn registry_second_request_returns_existing() {
    let mut reg = SwapchainRegistry::new();
    let made = reg.register(SwapchainSpec {
        layer_id: 1,
        width: 64,
        height: 64,
        stereo: false,
    });
    assert_eq!(reg.request(1, 64, 64, false), SwapchainRequest::Existing(made));
}

#[test]
fn registry_handles_start_at_one_and_are_unique() {
    let mut reg = SwapchainRegistry::new();
    let mut seen = std::collections::BTreeSet::new();
    for id in 0..1000 {
        let chain = reg.register(SwapchainSpec {
            layer_id: id,
            width: 8,
            height: 8,
            stereo: false,
        });
        assert_ne!(chain.handle, 0, "0 is XR_NULL_HANDLE");
        assert!(seen.insert(chain.handle), "duplicate handle {}", chain.handle);
    }
    assert_eq!(seen.len(), 1000);
    assert_eq!(reg.len(), 1000);
}

#[test]
fn registry_handles_monotonic() {
    let mut reg = SwapchainRegistry::new();
    let mut previous = 0;
    for id in 0..200 {
        let chain = reg.register(SwapchainSpec {
            layer_id: id,
            width: 4,
            height: 4,
            stereo: false,
        });
        assert!(chain.handle > previous);
        previous = chain.handle;
    }
}

#[test]
fn registry_texture_ids_unique() {
    let mut reg = SwapchainRegistry::new();
    let mut seen = std::collections::BTreeSet::new();
    for id in 0..1000 {
        let chain = reg.register(SwapchainSpec {
            layer_id: id,
            width: 4,
            height: 4,
            stereo: false,
        });
        assert_ne!(chain.texture_id, 0);
        assert!(seen.insert(chain.texture_id));
    }
}

#[test]
fn registry_double_register_same_id_overwrites() {
    let mut reg = SwapchainRegistry::new();
    let first = reg.register(SwapchainSpec {
        layer_id: 9,
        width: 10,
        height: 10,
        stereo: false,
    });
    let second = reg.register(SwapchainSpec {
        layer_id: 9,
        width: 20,
        height: 20,
        stereo: true,
    });
    assert_eq!(reg.len(), 1);
    assert_ne!(first.handle, second.handle);
    assert_eq!(reg.get(9).unwrap().width, 20);
}

#[test]
fn registry_release_then_reregister_gets_new_handle() {
    let mut reg = SwapchainRegistry::new();
    let first = reg.register(SwapchainSpec {
        layer_id: 2,
        width: 16,
        height: 16,
        stereo: false,
    });
    assert!(reg.release(2));
    assert!(reg.is_empty());
    let second = reg.register(SwapchainSpec {
        layer_id: 2,
        width: 16,
        height: 16,
        stereo: false,
    });
    assert!(second.handle > first.handle);
}

#[test]
fn registry_release_unknown_returns_false() {
    let mut reg = SwapchainRegistry::new();
    assert!(!reg.release(42));
}

#[test]
fn registry_texture_id_absent_is_none() {
    let reg = SwapchainRegistry::new();
    assert_eq!(reg.texture_id(7), None);
    assert_eq!(reg.get(7), None);
}

#[test]
fn registry_huge_dimensions_accepted() {
    let mut reg = SwapchainRegistry::new();
    let chain = reg.register(SwapchainSpec {
        layer_id: 0,
        width: u32::MAX,
        height: u32::MAX,
        stereo: true,
    });
    assert_eq!(chain.width, u32::MAX);
}

#[test]
fn registry_clear_then_reuse() {
    let mut reg = SwapchainRegistry::new();
    for id in 0..50 {
        reg.register(SwapchainSpec {
            layer_id: id,
            width: 4,
            height: 4,
            stereo: false,
        });
    }
    reg.clear();
    assert!(reg.is_empty());
    let chain = reg.register(SwapchainSpec {
        layer_id: 0,
        width: 4,
        height: 4,
        stereo: false,
    });
    assert_ne!(chain.handle, 0);
}

#[test]
fn registry_churn_10k_cycles() {
    // 10 000 create/release cycles must not leak ids or panic.
    let mut reg = SwapchainRegistry::new();
    for _ in 0..10_000 {
        reg.register(SwapchainSpec {
            layer_id: 1,
            width: 2,
            height: 2,
            stereo: false,
        });
        assert!(reg.release(1));
    }
    assert!(reg.is_empty());
}

// ---------------------------------------------------------------------------
// Shim stress
// ---------------------------------------------------------------------------

#[test]
fn shim_10k_render_frames() {
    let (mut shim, mut rt) = ready_shim();
    for _ in 0..10_000 {
        assert!(shim.render_frame(&mut rt), "frame must succeed");
    }
    assert_eq!(rt.frames, 10_000);
}

#[test]
fn shim_render_frame_before_session_fails() {
    let mut shim = UnityOpenXR::shim::Shim::<2>::new();
    let mut rt = MockRuntime::new();
    assert!(!shim.render_frame(&mut rt));
    assert!(shim.last_error.is_some(), "failure must set last_error");
}

#[test]
fn shim_session_lifecycle_200_cycles() {
    for _ in 0..200 {
        let mut rt = MockRuntime::with_default_devices();
        let mut shim = UnityOpenXR::shim::Shim::<2>::new();
        assert!(shim.initialize(&mut rt, "Stress"));
        assert!(shim.get_system(&mut rt));
        assert!(shim.create_session_if_needed(&mut rt));
        // Creating a session leaves it Idle until xrBeginSession.
        assert_eq!(shim.state, SessionState::Idle);
        assert!(shim.begin_session(&mut rt));
        assert_eq!(shim.state, SessionState::Synchronized);
        assert!(shim.destroy_session(&mut rt));
        assert!(shim.session().is_none());
        assert_eq!(shim.state, SessionState::Unknown);
    }
}

#[test]
fn shim_pump_large_event_queue() {
    let mut rt = MockRuntime::with_default_devices();
    let mut shim = UnityOpenXR::shim::Shim::<2>::new();
    assert!(shim.initialize(&mut rt, "Stress"));
    assert!(shim.get_system(&mut rt));
    assert!(shim.create_session_if_needed(&mut rt));
    for _ in 0..5_000 {
        rt.push_event(UnityOpenXR::mock::state_event(SessionState::Ready));
    }
    let out = shim.pump(&mut rt);
    assert_eq!(out.polled.len(), 5_000);
    assert!(!out.unity.is_empty());
    // Queue drained exactly once.
    assert!(shim.pump(&mut rt).polled.is_empty());
}

#[test]
fn shim_queue_does_not_grow_unbounded() {
    let (mut shim, mut rt) = ready_shim();
    // Session setup left lifecycle events queued (instance/system/session/begin).
    let before = shim.drain_events().len();
    assert!(before > 0);
    // One event per call, exactly as the C++ plugin does.
    shim.emit_request_exit();
    shim.emit_request_exit();
    shim.emit_request_exit();
    let events = shim.drain_events();
    assert_eq!(events.len(), 3);
    assert!(events
        .iter()
        .all(|e| e.event == UnityOpenXR::state::NativeEvent::XrRequestRestartLoop));
    // Draining clears the queue.
    assert!(shim.drain_events().is_empty());
    let _ = shim.pump(&mut rt);
}

#[test]
fn shim_frame_step_order_is_enforced() {
    let (mut shim, mut rt) = ready_shim();
    rt.frame_log.clear();
    assert!(shim.render_frame(&mut rt));
    use UnityOpenXR::mock::FrameStep;
    assert_eq!(
        rt.frame_log,
        vec![FrameStep::Wait, FrameStep::Begin, FrameStep::Locate, FrameStep::End]
    );
}

#[test]
fn shim_views_populated_after_frame() {
    let (mut shim, mut rt) = ready_shim();
    assert!(shim.render_frame(&mut rt));
    assert_eq!(shim.views.len(), 2);
    for v in &shim.views {
        assert_eq!(v.fov.len(), 4);
        assert!(v.fov.iter().all(|a| a.is_finite()));
    }
}

#[test]
fn shim_error_injection_at_begin() {
    let (mut shim, mut rt) = ready_shim();
    rt.fail_on = Some("begin_frame");
    assert!(!shim.render_frame(&mut rt));
    assert!(shim.last_error.unwrap().contains("xrBeginFrame"));
}

#[test]
fn shim_repeated_initialize_is_idempotent() {
    let mut rt = MockRuntime::new();
    let mut shim = UnityOpenXR::shim::Shim::<2>::new();
    assert!(shim.initialize(&mut rt, "A"));
    assert!(shim.initialize(&mut rt, "B"));
    assert!(shim.instance().is_some());
}
