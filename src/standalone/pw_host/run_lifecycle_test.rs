// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use super::*;
use neural_amp_modeler_rs::models::lstm::Lstm1x3;

#[test]
fn interrupted_backoff_preserves_the_pending_backend_failure() {
    let (stream, reason) =
        interrupted_backoff_failure("capture", "core lost during reconnect".to_owned());
    assert_eq!(stream, "capture");
    assert_eq!(reason, "core lost during reconnect");
}

#[test]
fn control_loop_gc_drain_reuses_the_caller_owned_parking_lot() {
    let (mut producer, mut consumer) = rtrb::RingBuffer::<GcItem>::new(8);
    let overflow = GcOverflowBuffer::new(4);
    let flags = RtStatusFlags::new();
    let mut parking_lot: [Option<GcItem>; 16] = Default::default();
    let lot_addr = std::ptr::addr_of!(parking_lot);

    producer
        .push(GcItem::Model(Box::new(
            neural_amp_modeler_rs::models::StaticModel::Lstm1x3(Box::new(Lstm1x3::new())),
        )))
        .expect("GC ring accepts one item");

    assert_eq!(
        drain_control_gc(&mut consumer, &overflow, &flags, &mut parking_lot),
        1
    );
    assert_eq!(
        std::ptr::addr_of!(parking_lot),
        lot_addr,
        "the control loop must not re-instantiate its parking lot"
    );
    assert_eq!(
        drain_control_gc(&mut consumer, &overflow, &flags, &mut parking_lot),
        0
    );
    assert_eq!(std::ptr::addr_of!(parking_lot), lot_addr);
}

fn reconnect_after_first_failure(
    max_attempts: u32,
) -> crate::standalone::pw_host::reconnect::ReconnectCycle {
    let policy = crate::standalone::pw_host::reconnect::ReconnectPolicy {
        max_attempts,
        ..crate::standalone::pw_host::reconnect::ReconnectPolicy::production()
    };
    let mut cycle = crate::standalone::pw_host::reconnect::ReconnectCycle::new(policy);
    assert!(cycle.begin_attempt().is_some());
    cycle
}

#[test]
fn shutdown_during_second_connect_backoff_keeps_the_connect_failure() {
    let sys = neural_amp_modeler_rs::common::diagnostics::SystemSnapshot::capture();
    let backend = crate::standalone::pw_host::SharedBackendStatus::new();
    let mut reconnect = reconnect_after_first_failure(6);
    let decision = super::retry::handle_attempt_error_with(
        "connection refused",
        "connect",
        "core",
        &sys,
        &mut reconnect,
        &backend,
        None,
        |_| true,
    );
    match decision {
        Ok(RetryDecision::BreakHost((stream, reason))) => {
            assert_eq!(stream, "core");
            assert!(
                reason.contains("connect failed: connection refused"),
                "{reason}"
            );
            assert!(reason.contains("interrupted"), "{reason}");
        }
        Ok(RetryDecision::Retry(_)) => panic!("a shutdown during backoff must not retry"),
        Err(error) => panic!("reconnect failures must not fail fast: {error}"),
    }
}

#[test]
fn shutdown_during_second_stream_setup_backoff_keeps_the_setup_failure() {
    let sys = neural_amp_modeler_rs::common::diagnostics::SystemSnapshot::capture();
    let backend = crate::standalone::pw_host::SharedBackendStatus::new();
    let mut reconnect = reconnect_after_first_failure(6);
    let decision = super::retry::handle_attempt_error_with(
        "no sink node",
        "stream-setup",
        "stream_setup",
        &sys,
        &mut reconnect,
        &backend,
        None,
        |_| true,
    );
    match decision {
        Ok(RetryDecision::BreakHost((stream, reason))) => {
            assert_eq!(stream, "stream_setup");
            assert!(
                reason.contains("stream-setup failed: no sink node"),
                "{reason}"
            );
        }
        Ok(RetryDecision::Retry(_)) => panic!("a shutdown during backoff must not retry"),
        Err(error) => panic!("reconnect failures must not fail fast: {error}"),
    }
}

#[test]
fn completed_backoff_requests_another_attempt() {
    let sys = neural_amp_modeler_rs::common::diagnostics::SystemSnapshot::capture();
    let backend = crate::standalone::pw_host::SharedBackendStatus::new();
    let mut reconnect = reconnect_after_first_failure(6);
    let decision = super::retry::handle_attempt_error_with(
        "connection refused",
        "connect",
        "core",
        &sys,
        &mut reconnect,
        &backend,
        None,
        |_| false,
    );
    assert!(matches!(decision, Ok(RetryDecision::Retry(_))));
    assert_eq!(reconnect.attempts_made(), 2);
}

#[test]
fn completed_backoff_chains_the_intermediate_failure_into_the_retry_cause() {
    let sys = neural_amp_modeler_rs::common::diagnostics::SystemSnapshot::capture();
    let backend = crate::standalone::pw_host::SharedBackendStatus::new();
    let mut reconnect = reconnect_after_first_failure(6);
    let pending = ("capture", "core lost during reconnect".to_owned());
    let decision = super::retry::handle_attempt_error_with(
        "connection refused",
        "connect",
        "core",
        &sys,
        &mut reconnect,
        &backend,
        Some(&pending),
        |_| false,
    );
    match decision {
        Ok(RetryDecision::Retry((stream, cause))) => {
            assert_eq!(stream, "core");
            assert!(cause.starts_with("connect failed: connection refused"));
            assert!(cause.contains("previous failure (capture): core lost during reconnect"));
        }
        _ => panic!("a completed backoff must retry carrying the intermediate cause"),
    }
}

#[test]
fn first_connect_failure_still_fails_fast() {
    let sys = neural_amp_modeler_rs::common::diagnostics::SystemSnapshot::capture();
    let backend = crate::standalone::pw_host::SharedBackendStatus::new();
    let mut reconnect = crate::standalone::pw_host::reconnect::ReconnectCycle::new(
        crate::standalone::pw_host::reconnect::ReconnectPolicy::production(),
    );
    let decision = super::retry::handle_attempt_error_with(
        "connection refused",
        "connect",
        "core",
        &sys,
        &mut reconnect,
        &backend,
        None,
        |_| panic!("the first attempt must not back off"),
    );
    match decision {
        Err(error) => assert_eq!(error, "connection refused"),
        Ok(_) => panic!("the initial connection must fail fast"),
    }
}

#[test]
fn exhausted_budget_reports_the_last_failure() {
    let sys = neural_amp_modeler_rs::common::diagnostics::SystemSnapshot::capture();
    let backend = crate::standalone::pw_host::SharedBackendStatus::new();
    let mut reconnect = reconnect_after_first_failure(1);
    let decision = super::retry::handle_attempt_error_with(
        "connection refused",
        "connect",
        "core",
        &sys,
        &mut reconnect,
        &backend,
        None,
        |_| panic!("an exhausted budget must not back off"),
    );
    match decision {
        Ok(RetryDecision::BreakHost((stream, reason))) => {
            assert_eq!(stream, "core");
            assert_eq!(reason, "connect failed: connection refused");
        }
        _ => panic!("an exhausted budget must break the host with the failure"),
    }
}

#[test]
fn retry_failure_chains_the_previous_episode_cause() {
    let sys = neural_amp_modeler_rs::common::diagnostics::SystemSnapshot::capture();
    let backend = crate::standalone::pw_host::SharedBackendStatus::new();
    let mut reconnect = reconnect_after_first_failure(6);
    let pending = ("playback", "stream disconnected".to_owned());
    let decision = super::retry::handle_attempt_error_with(
        "connection refused",
        "connect",
        "core",
        &sys,
        &mut reconnect,
        &backend,
        Some(&pending),
        |_| true,
    );
    match decision {
        Ok(RetryDecision::BreakHost((stream, reason))) => {
            assert_eq!(stream, "core");
            assert!(reason.contains("connect failed: connection refused"));
            assert!(reason.contains("previous failure (playback): stream disconnected"));
        }
        _ => panic!("shutdown during retry must break with both causes"),
    }
}

#[test]
fn exhausted_retry_budget_chains_the_previous_episode_cause() {
    let sys = neural_amp_modeler_rs::common::diagnostics::SystemSnapshot::capture();
    let backend = crate::standalone::pw_host::SharedBackendStatus::new();
    let mut reconnect = reconnect_after_first_failure(1);
    let pending = ("capture", "device removed".to_owned());
    let decision = super::retry::handle_attempt_error_with(
        "no sink node",
        "stream-setup",
        "stream_setup",
        &sys,
        &mut reconnect,
        &backend,
        Some(&pending),
        |_| panic!("an exhausted budget must not back off"),
    );
    match decision {
        Ok(RetryDecision::BreakHost((stream, reason))) => {
            assert_eq!(stream, "stream_setup");
            assert!(reason.contains("stream-setup failed: no sink node"));
            assert!(reason.contains("previous failure (capture): device removed"));
        }
        _ => panic!("exhausted budget must preserve both causes"),
    }
}
