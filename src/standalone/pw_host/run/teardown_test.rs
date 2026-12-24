// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use super::*;
use crate::standalone::pw_host::SharedBackendStatus;
use crate::standalone::pw_host::reconnect::{ReconnectCycle, ReconnectPolicy};
use crate::standalone::pw_host::rt_callback::RT_STATUS_PANIC_CAPTURED;
use crate::standalone::pw_host::status::observe_stream_state;
use pipewire as pw;

#[test]
fn panic_latched_after_backend_failure_stays_terminal_and_keeps_both_causes() {
    let rt = RtStatusFlags::new();
    rt.set_flag(RT_STATUS_PANIC_CAPTURED);
    let mut failure = Some(("capture", "backend lost the capture stream".to_owned()));

    let terminal = observe_late_panic(&rt, &mut failure);
    assert!(terminal, "the latch alone must make the instance terminal");
    let (stream, reason) = failure.clone().expect("failure must be retained");
    assert_eq!(stream, "capture", "the backend cause stays primary");
    assert!(reason.contains("backend lost the capture stream"));
    assert!(reason.contains("panic captured in an RT callback closure"));

    let mut reconnect = ReconnectCycle::new(ReconnectPolicy::production());
    let backend = SharedBackendStatus::new();
    let (after, preserved) =
        decide_after_teardown_with(failure, terminal, &mut reconnect, &backend, |_| -> bool {
            panic!("a terminal panic must never back off or reconnect")
        });
    assert!(matches!(after, AfterTeardown::Exit));
    assert_eq!(reconnect.attempts_made(), 0, "no reconnect after a panic");
    assert_eq!(preserved.map(|(stream, _)| stream), Some("capture"));
}

#[test]
fn panic_observed_only_at_shutdown_is_terminal_without_prior_failure() {
    let rt = RtStatusFlags::new();
    rt.set_flag(RT_STATUS_PANIC_CAPTURED);
    let mut failure = None;

    let terminal = observe_late_panic(&rt, &mut failure);
    assert!(terminal);
    assert_eq!(
        failure.as_ref().map(|(stream, _)| *stream),
        Some("rt_callback")
    );

    let before = failure.clone();
    assert!(observe_late_panic(&rt, &mut failure));
    assert_eq!(
        failure, before,
        "a repeated observation must not append the same cause twice"
    );

    let mut reconnect = ReconnectCycle::new(ReconnectPolicy::production());
    let backend = SharedBackendStatus::new();
    let (after, _) =
        decide_after_teardown_with(failure, terminal, &mut reconnect, &backend, |_| -> bool {
            panic!("a terminal panic must never back off")
        });
    assert!(matches!(after, AfterTeardown::Exit));
    assert_eq!(reconnect.attempts_made(), 0);
}

#[test]
fn backend_failure_without_panic_stays_reconnect_eligible() {
    let rt = RtStatusFlags::new();
    let mut failure = Some(("playback", "stream disconnected".to_owned()));
    let before = failure.clone();

    assert!(!observe_late_panic(&rt, &mut failure));
    assert_eq!(failure, before, "no latch must leave the cause untouched");

    let mut reconnect = ReconnectCycle::new(ReconnectPolicy::production());
    let backend = SharedBackendStatus::new();
    let (after, preserved) =
        decide_after_teardown_with(failure.clone(), false, &mut reconnect, &backend, |_| false);
    assert!(matches!(after, AfterTeardown::Reconnect));
    assert_eq!(reconnect.attempts_made(), 1);
    assert_eq!(
        preserved,
        Some(("playback", "stream disconnected".to_owned())),
        "reconnect must carry the episode failure as pending until recovery is confirmed"
    );
}

#[test]
fn shutdown_interrupting_the_backoff_keeps_the_backend_failure() {
    let rt = RtStatusFlags::new();
    let mut failure = Some(("playback", "stream disconnected".to_owned()));
    assert!(!observe_late_panic(&rt, &mut failure));

    let mut reconnect = ReconnectCycle::new(ReconnectPolicy::production());
    let backend = SharedBackendStatus::new();
    let (after, preserved) =
        decide_after_teardown_with(failure, false, &mut reconnect, &backend, |_| true);
    assert!(matches!(after, AfterTeardown::Exit));
    let (stream, reason) = preserved.expect("interrupted backoff must keep the failure");
    assert_eq!(stream, "playback");
    assert_eq!(reason, "stream disconnected");
}

#[test]
fn panic_plus_late_backend_error_preserves_both_and_stays_terminal() {
    let rt = RtStatusFlags::new();
    rt.set_flag(RT_STATUS_PANIC_CAPTURED);
    let backend = SharedBackendStatus::new();
    let mut failure = None;

    let terminal = observe_late_panic(&rt, &mut failure);
    backend.mark_failed("playback", "stream error observed during stop");
    observe_late_backend_failure(&backend, &mut failure);

    assert!(terminal);
    let (stream, reason) = failure.expect("both diagnoses must be preserved");
    assert_eq!(stream, "rt_callback");
    assert!(reason.contains("panic captured in an RT callback closure"));
    assert!(reason.contains("backend failure during teardown (playback)"));
    assert!(reason.contains("stream error observed during stop"));

    let mut reconnect = ReconnectCycle::new(ReconnectPolicy::production());
    let (after, preserved) = decide_after_teardown_with(
        Some((stream, reason)),
        terminal,
        &mut reconnect,
        &backend,
        |_| panic!("a terminal panic must never back off"),
    );
    assert!(matches!(after, AfterTeardown::Exit));
    assert_eq!(
        reconnect.attempts_made(),
        0,
        "no retry when panic is terminal"
    );
    let (_, preserved_reason) = preserved.expect("failure must be returned for exit code 5");
    assert!(preserved_reason.contains("panic captured"));
    assert!(preserved_reason.contains("stream error observed during stop"));
}

#[test]
fn prior_backend_failure_is_not_duplicated_after_late_panic() {
    let rt = RtStatusFlags::new();
    rt.set_flag(RT_STATUS_PANIC_CAPTURED);
    let backend = SharedBackendStatus::new();
    backend.mark_failed("playback", "stream disconnected");
    let mut failure = Some(("playback", "stream disconnected".to_owned()));

    let terminal = observe_late_panic(&rt, &mut failure);
    observe_late_backend_failure(&backend, &mut failure);
    assert!(terminal);
    let (_, reason) = failure.expect("failure must be retained");
    assert!(reason.contains("stream disconnected"));
    assert!(reason.contains("panic captured"));
    assert_eq!(
        reason.matches("backend failure during teardown").count(),
        0,
        "the original backend cause must not be appended twice"
    );
}

#[test]
fn genuine_late_backend_error_without_panic_is_not_a_clean_exit() {
    let backend = SharedBackendStatus::new();
    backend.mark_failed("capture", "pw_stream_destroy failed");
    let mut failure = None;
    observe_late_backend_failure(&backend, &mut failure);
    assert_eq!(
        failure,
        Some(("capture", "pw_stream_destroy failed".to_owned()))
    );

    let mut reconnect = ReconnectCycle::new(ReconnectPolicy::production());
    let (after, preserved) =
        decide_after_teardown_with(failure, false, &mut reconnect, &backend, |_| true);
    assert!(matches!(after, AfterTeardown::Exit));
    let (stream, reason) = preserved.expect("late genuine error must reach the exit path");
    assert_eq!(stream, "capture");
    assert!(reason.contains("pw_stream_destroy failed"));
    assert_eq!(
        crate::standalone::exit::ExitKind::Backend.code(),
        5,
        "backend exit path maps to contractual code 5"
    );
}

#[test]
fn expected_teardown_unconnected_is_not_treated_as_late_failure() {
    let backend = SharedBackendStatus::new();
    let _guard = backend.enter_teardown();
    observe_stream_state(
        "capture",
        pw::stream::StreamState::Streaming,
        pw::stream::StreamState::Unconnected,
        &backend,
    );
    let mut failure = None;
    observe_late_backend_failure(&backend, &mut failure);
    assert!(
        failure.is_none(),
        "expected teardown event must stay ignored"
    );
}

#[test]
fn sigterm_before_recovery_confirmation_keeps_pending_failure() {
    let pending = Some(("playback", "stream disconnected".to_owned()));
    let merged = merge_pending_failure(None, pending);
    assert_eq!(
        merged,
        Some(("playback", "stream disconnected".to_owned())),
        "SIGTERM before confirmed recovery must keep the prior failure for exit 5"
    );
}

#[test]
fn newer_instance_failure_keeps_pending_cause_as_secondary() {
    let current = Some(("core", "connect failed: refused".to_owned()));
    let pending = Some(("playback", "stream disconnected".to_owned()));
    let (stream, reason) = merge_pending_failure(current, pending).unwrap();
    assert_eq!(stream, "core");
    assert!(reason.starts_with("connect failed: refused"));
    assert!(reason.contains("previous failure (playback): stream disconnected"));
}
