// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use super::*;
use crate::standalone::pw_host::output_pw;
use neural_amp_modeler_rs::common::spsc::{RtStatusFlags, SHUTDOWN};
use pipewire::stream::StreamState;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// RAII guard restoring the process-global `SHUTDOWN` flag (same pattern as
/// `signals_test.rs`) so the SLA test leaves the flag pristine.
struct ShutdownRestore(bool);

impl ShutdownRestore {
    fn capture() -> Self {
        Self(SHUTDOWN.load(Ordering::Acquire))
    }
}

impl Drop for ShutdownRestore {
    fn drop(&mut self) {
        SHUTDOWN.store(self.0, Ordering::Release);
    }
}

static PANIC_HOOK_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

type PanicHookFn = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;
type ArcPanicHookFn = Arc<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send + 'static>;

/// RAII guard that restores the previous panic hook upon drop, ensuring
/// test isolation even if an assertion or unexpected unwind occurs.
struct PanicHookGuard {
    prev: Option<PanicHookFn>,
}

impl Drop for PanicHookGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.prev.take() {
            std::panic::set_hook(prev);
        }
    }
}

/// Initializes the global `NamLogger` and sets the level to `Trace` under
/// `LOGGER_STATE_LOCK` with RAII restoration so the disconnect tests can assert
/// the log level of disconnect records.
fn init_log_capture() -> crate::standalone::test_logger::LoggerLevelGuard {
    crate::standalone::test_logger::acquire_logger_level(log::LevelFilter::Trace)
}

/// Returns the buffered log records (after [`init_log_capture`]), if the
/// global logger is available.
fn captured_logs() -> Option<Vec<neural_amp_modeler_rs::common::diagnostics::logger::LogRecord>> {
    neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer()
        .map(|buffer| buffer.snapshot())
}

#[test]
fn new_defaults_to_starting_and_healthy() {
    let backend = SharedBackendStatus::new();
    assert_eq!(backend.state(), BackendState::Starting);
    assert!(!backend.is_failed());
    assert_eq!(backend.failure(), None);
}

#[test]
fn mark_running_and_degraded_are_observable() {
    let backend = SharedBackendStatus::new();
    backend.mark_running();
    assert_eq!(backend.state(), BackendState::Running);
    assert!(!backend.is_failed());

    backend.mark_degraded("SPA format contract violated on capture: NotStereo(1)");
    assert_eq!(
        backend.state(),
        BackendState::Degraded {
            reason: "SPA format contract violated on capture: NotStereo(1)".into(),
        }
    );
    assert!(!backend.is_failed());
}

#[test]
fn is_running_mirrors_state_transitions() {
    let backend = SharedBackendStatus::new();
    assert!(!backend.is_running(), "Starting is not Running");

    backend.mark_running();
    assert!(backend.is_running());

    // Leaving Running (Degraded here) clears the lock-free mirror.
    backend.mark_degraded("contract");
    assert!(!backend.is_running());

    // Both streams active drives Starting → Running and sets the mirror.
    let backend = SharedBackendStatus::new();
    backend.set_stream_active("capture", true);
    assert!(!backend.is_running(), "one active stream is not enough");
    backend.set_stream_active("playback", true);
    assert!(backend.is_running());

    // One stream dropping returns to Starting and clears the mirror.
    backend.set_stream_active("playback", false);
    assert!(!backend.is_running());

    // A sticky failure and the reconnect transition both keep it false.
    backend.mark_failed("capture", "boom");
    assert!(!backend.is_running());
    backend.begin_reconnect(1, 6, Duration::from_millis(250));
    assert!(!backend.is_running());
}

#[test]
fn mark_failed_is_sticky_and_exposes_detail() {
    let backend = SharedBackendStatus::new();
    backend.mark_failed("capture", "daemon disconnected");
    assert!(backend.is_failed());
    assert_eq!(
        backend.failure(),
        Some(("capture", "daemon disconnected".to_string()))
    );
    assert_eq!(
        backend.state(),
        BackendState::Failed {
            stream: "capture",
            reason: "daemon disconnected".into(),
        }
    );

    // Sticky: neither Running nor Degraded can erase the failure.
    backend.mark_running();
    backend.mark_degraded("late recovery attempt");
    assert!(backend.is_failed());
    assert_eq!(
        backend.failure(),
        Some(("capture", "daemon disconnected".to_string()))
    );
}

#[test]
fn observe_rt_panic_transitions_backend_to_failed() {
    // A panic contained inside an RT callback (the capture
    // and playback `process` closures run under `run_rt_callback_body`) raises
    // the fatal `RT_STATUS_PANIC_CAPTURED` latch; the main control loop's
    // `observe_rt_panic` poll must transition the backend to `Failed` so the
    // ordered teardown — including `RecordingWorkerGuard::shutdown` with the
    // WAV finalized — runs instead of an `abort` with a corrupted capture.
    use crate::standalone::pw_host::rt_callback::{RT_STATUS_PANIC_CAPTURED, run_rt_callback_body};

    let rt = Arc::new(RtStatusFlags::default());
    let backend = SharedBackendStatus::with_rt_status(Arc::clone(&rt));

    // No panic observed yet -> no transition.
    assert!(!observe_rt_panic(&rt, &backend));
    assert!(!backend.is_failed());

    // Contain a panic exactly like the RT closures do and observe the fatal
    // flag on the next control-loop poll.
    let ok = run_rt_callback_body(
        &rt,
        std::panic::AssertUnwindSafe(|| {
            panic!("injected RT callback panic");
        }),
    );
    assert!(!ok, "panicking body must report failure");
    assert!(
        rt.check_flag(RT_STATUS_PANIC_CAPTURED),
        "panic must raise the fatal RT flag"
    );

    assert!(observe_rt_panic(&rt, &backend));
    assert!(backend.is_failed());
    assert_eq!(
        backend.state(),
        BackendState::Failed {
            stream: "rt_callback",
            reason: "panic captured in an RT callback closure (contained — no abort, ordered teardown follows)".into(),
        }
    );
    assert_eq!(
        backend.failure(),
        Some((
            "rt_callback",
            "panic captured in an RT callback closure (contained — no abort, ordered teardown follows)".to_string()
        ))
    );
}

#[test]
fn repeated_rt_panic_invocations_execute_hook_exactly_once() {
    // After an initial panic contained by catch_unwind in `run_rt_callback_body`,
    // the PipeWire data loop continues to invoke the `process()` RT callback at
    // every audio quantum until the main control loop observes
    // `RT_STATUS_PANIC_CAPTURED` (≤100 ms) and stops the thread loop.
    //
    // Without the early latch check, every subsequent quantum would re-execute
    // the callback body, trigger a new panic, and run the panic hook
    // (with filesystem operations/fsync) repeatedly inside the SCHED_FIFO thread.
    //
    // This test installs an instrumented panic hook with an atomic execution
    // counter, injects a panic into the RT callback, and simulates 50 subsequent
    // callback invocations before the control loop observes the latch, plus 10
    // invocations while thread_loop.stop() is in-flight.
    //
    // Invariant: the panic hook executes EXACTLY ONCE, all subsequent callback
    // invocations return `false` without executing their body, and
    // `observe_rt_panic` successfully transitions the backend to `Failed`.
    use crate::standalone::pw_host::rt_callback::{RT_STATUS_PANIC_CAPTURED, run_rt_callback_body};
    use std::sync::atomic::AtomicUsize;

    let _hook_lock = PANIC_HOOK_TEST_LOCK.lock().unwrap();

    let hook_executions = Arc::new(AtomicUsize::new(0));
    let hook_executions_cb = Arc::clone(&hook_executions);

    let prev_hook: ArcPanicHookFn = Arc::from(std::panic::take_hook());
    let prev_for_guard = Arc::clone(&prev_hook);
    let prev_for_hook = Arc::clone(&prev_hook);

    let _guard = PanicHookGuard {
        prev: Some(Box::new(move |info| prev_for_guard(info))),
    };

    std::panic::set_hook(Box::new(move |info| {
        let is_target_panic = info
            .payload()
            .downcast_ref::<&str>()
            .is_some_and(|&s| s == "injected RT callback repeated panic test")
            || info
                .payload()
                .downcast_ref::<String>()
                .is_some_and(|s| s == "injected RT callback repeated panic test");

        if is_target_panic {
            hook_executions_cb.fetch_add(1, Ordering::SeqCst);
        } else {
            prev_for_hook(info);
        }
    }));

    let rt = Arc::new(RtStatusFlags::default());
    let backend = SharedBackendStatus::with_rt_status(Arc::clone(&rt));
    let body_executions = Arc::new(AtomicUsize::new(0));

    // Phase 1: Pre-conditions — clean starting state.
    assert!(!backend.is_failed());
    assert_eq!(backend.state(), BackendState::Starting);
    assert!(!observe_rt_panic(&rt, &backend));
    assert_eq!(hook_executions.load(Ordering::SeqCst), 0);
    assert_eq!(body_executions.load(Ordering::SeqCst), 0);

    // Phase 2: First quantum — an unexpected panic occurs in the RT callback.
    let body_exec_clone = Arc::clone(&body_executions);
    let ok1 = run_rt_callback_body(
        &rt,
        std::panic::AssertUnwindSafe(|| {
            body_exec_clone.fetch_add(1, Ordering::SeqCst);
            panic!("injected RT callback repeated panic test");
        }),
    );
    assert!(!ok1, "panicking RT callback must report failure");
    assert!(
        rt.check_flag(RT_STATUS_PANIC_CAPTURED),
        "panic must latch RT_STATUS_PANIC_CAPTURED"
    );
    assert_eq!(
        body_executions.load(Ordering::SeqCst),
        1,
        "callback body must have executed once"
    );
    assert_eq!(
        hook_executions.load(Ordering::SeqCst),
        1,
        "panic hook must have executed once on initial panic"
    );

    // Phase 3: Simulate 50 subsequent audio quanta arriving before the control
    // loop observation window fires (e.g. 50 × 2.6 ms ≈ 130 ms of quanta).
    // In all subsequent invocations, the early latch check MUST suppress
    // the callback body, preventing repeat panics and repeat hook runs.
    const SUBSEQUENT_QUANTA: usize = 50;
    for q in 1..=SUBSEQUENT_QUANTA {
        let body_exec_clone = Arc::clone(&body_executions);
        let ok = run_rt_callback_body(
            &rt,
            std::panic::AssertUnwindSafe(|| {
                body_exec_clone.fetch_add(1, Ordering::SeqCst);
                panic!("injected RT callback repeated panic test");
            }),
        );
        assert!(!ok, "subsequent quantum #{q} must return false");
    }

    assert_eq!(
        body_executions.load(Ordering::SeqCst),
        1,
        "callback body must NOT re-execute during subsequent quanta"
    );
    assert_eq!(
        hook_executions.load(Ordering::SeqCst),
        1,
        "panic hook must NOT re-execute during subsequent quanta"
    );

    // Phase 4: Control loop polling tick (<100 ms) observes the fatal latch.
    assert!(
        observe_rt_panic(&rt, &backend),
        "observe_rt_panic must detect RT_STATUS_PANIC_CAPTURED"
    );
    assert!(
        backend.is_failed(),
        "backend must transition to Failed state"
    );
    assert_eq!(
        backend.state(),
        BackendState::Failed {
            stream: "rt_callback",
            reason: "panic captured in an RT callback closure (contained — no abort, ordered teardown follows)".into(),
        }
    );
    assert_eq!(
        backend.failure(),
        Some((
            "rt_callback",
            "panic captured in an RT callback closure (contained — no abort, ordered teardown follows)".to_string()
        ))
    );

    // Phase 5: Additional quanta arriving while thread_loop.stop() is in-flight.
    for q in 1..=10 {
        let body_exec_clone = Arc::clone(&body_executions);
        let ok = run_rt_callback_body(
            &rt,
            std::panic::AssertUnwindSafe(|| {
                body_exec_clone.fetch_add(1, Ordering::SeqCst);
                panic!("injected RT callback repeated panic test");
            }),
        );
        assert!(!ok, "post-observation quantum #{q} must return false");
    }

    // Phase 6: Subsequent control loop poll ticks remain stable.
    assert!(
        observe_rt_panic(&rt, &backend),
        "observe_rt_panic remains true on sticky latch"
    );
    assert!(backend.is_failed());

    // Final invariant assertions:
    assert_eq!(
        hook_executions.load(Ordering::SeqCst),
        1,
        "panic hook must execute EXACTLY ONCE despite 61 callback invocations"
    );
    assert_eq!(
        body_executions.load(Ordering::SeqCst),
        1,
        "callback body must execute EXACTLY ONCE despite 61 callback invocations"
    );
}

#[test]
fn mark_terminated_closes_lifecycle() {
    let backend = SharedBackendStatus::new();
    backend.mark_running();
    backend.mark_terminated();
    assert_eq!(backend.state(), BackendState::Terminated);
}

#[test]
fn begin_reconnect_clears_failure_and_publishes_reconnecting() {
    // Entering the bounded reconnect cycle must clear the sticky failure so
    // the fresh instance's `mark_running` is not a no-op, and must publish the
    // observable `Reconnecting` transition.
    let backend = SharedBackendStatus::new();
    backend.mark_failed("capture", "daemon restart");
    assert!(backend.is_failed());

    backend.begin_reconnect(1, 3, Duration::from_millis(250));
    assert!(!backend.is_failed(), "sticky failure cleared for recovery");
    assert_eq!(
        backend.failure(),
        None,
        "failure detail cleared for recovery"
    );
    assert_eq!(
        backend.state(),
        BackendState::Reconnecting {
            attempt: 1,
            total_attempts: 3,
            next_backoff: Duration::from_millis(250),
        }
    );
}

#[test]
fn successful_reconnect_returns_backend_to_running() {
    // The fresh instance reaches `Streaming` → `mark_running` must transition
    // `Reconnecting` → `Running` (the recovery completed observably).
    let backend = SharedBackendStatus::new();
    backend.mark_failed("playback", "stream disconnected from the audio backend");
    backend.begin_reconnect(1, 3, Duration::from_millis(250));
    backend.mark_running();
    assert_eq!(backend.state(), BackendState::Running);
    assert!(!backend.is_failed());
}

#[test]
fn failure_after_successful_reconnect_is_observable_again() {
    // A daemon that dies a second time after a recovered reconnect must be
    // observed as a fresh failure — the cycle budget governs how many more
    // attempts are allowed, but never swallows the event.
    let backend = SharedBackendStatus::new();
    backend.begin_reconnect(1, 3, Duration::from_millis(250));
    backend.mark_running();
    observe_stream_state(
        "capture",
        StreamState::Streaming,
        StreamState::Error("daemon died again".into()),
        &backend,
    );
    assert!(backend.is_failed());
    assert_eq!(
        backend.failure(),
        Some(("capture", "daemon died again".to_string()))
    );
}

#[test]
fn observe_error_transitions_backend_to_failed() {
    let backend = SharedBackendStatus::new();
    observe_stream_state(
        "capture",
        StreamState::Streaming,
        StreamState::Error("connection reset by peer".into()),
        &backend,
    );
    assert!(backend.is_failed());
    assert_eq!(
        backend.failure(),
        Some(("capture", "connection reset by peer".to_string()))
    );
}

#[test]
fn observe_unconnected_after_streaming_marks_failed() {
    // Strict path: without `SHUTDOWN` the post-streaming
    // disconnect is an unexpected drop — it must fail the backend and be
    // logged at `ERROR` (daemon restart/crash alarm).
    let _shutdown_lock = crate::standalone::SHUTDOWN_TEST_LOCK
        .lock()
        .expect("shutdown test lock");
    let _shutdown = ShutdownRestore::capture();
    SHUTDOWN.store(false, Ordering::Release);
    let _log_guard = init_log_capture();

    let backend = SharedBackendStatus::new();
    observe_stream_state(
        "playback",
        StreamState::Streaming,
        StreamState::Unconnected,
        &backend,
    );
    assert!(backend.is_failed());
    assert_eq!(
        backend.failure(),
        Some((
            "playback",
            "stream disconnected from the audio backend".to_string()
        ))
    );

    if let Some(records) = captured_logs() {
        let strict = records
            .iter()
            .find(|r| r.message.contains("disconnected from the audio backend"));
        assert!(
            strict.is_some(),
            "unexpected drop must produce an ERROR log record"
        );
        assert_eq!(
            strict.unwrap().level,
            "ERROR",
            "unexpected drop must be logged at ERROR"
        );
    }
}

#[test]
fn observe_unconnected_during_shutdown_is_cooperative_and_not_fatal() {
    // Cooperative path: on a graceful termination (SIGINT /
    // SIGTERM raising `SHUTDOWN`), the streams destroyed by
    // `thread_loop.stop()` emit a post-streaming `Unconnected`. That disconnect
    // is expected — it must NOT transition the backend to the sticky `Failed`
    // state (no false "daemon crash" alarm) and must be logged below `ERROR`.
    let _shutdown_lock = crate::standalone::SHUTDOWN_TEST_LOCK
        .lock()
        .expect("shutdown test lock");
    let _shutdown = ShutdownRestore::capture();
    SHUTDOWN.store(true, Ordering::Release);
    let _log_guard = init_log_capture();

    let backend = SharedBackendStatus::new();
    backend.mark_running();
    observe_stream_state(
        "capture",
        StreamState::Streaming,
        StreamState::Unconnected,
        &backend,
    );

    assert!(
        !backend.is_failed(),
        "cooperative disconnect must not fail the backend"
    );
    assert!(
        !matches!(backend.state(), BackendState::Failed { .. }),
        "state must not become Failed during cooperative shutdown"
    );
    assert_eq!(backend.failure(), None);
    assert_eq!(
        backend.state(),
        BackendState::Starting,
        "the deactivated stream returns the backend to Starting during teardown"
    );

    if let Some(records) = captured_logs() {
        let coop = records.iter().find(|r| {
            r.message
                .contains("disconnected cooperatively during shutdown")
        });
        assert!(
            coop.is_some(),
            "cooperative disconnect must produce a log record"
        );
        let level = coop.unwrap().level.as_str();
        assert!(
            level == "INFO" || level == "DEBUG",
            "cooperative disconnect must be logged at INFO/DEBUG, got {level}"
        );
    }
}

#[test]
fn observe_error_stays_fatal_even_during_shutdown() {
    // Scope guard: `SHUTDOWN` only downgrades the cooperative
    // disconnect (`Unconnected`). A genuine `StreamState::Error` remains fatal
    // even while shutting down — a failing stream is never masked as expected.
    let _shutdown_lock = crate::standalone::SHUTDOWN_TEST_LOCK
        .lock()
        .expect("shutdown test lock");
    let _shutdown = ShutdownRestore::capture();
    SHUTDOWN.store(true, Ordering::Release);

    let backend = SharedBackendStatus::new();
    observe_stream_state(
        "capture",
        StreamState::Streaming,
        StreamState::Error("node failure".into()),
        &backend,
    );
    assert!(backend.is_failed());
    assert_eq!(
        backend.failure(),
        Some(("capture", "node failure".to_string()))
    );
}

#[test]
fn observe_unconnected_after_paused_marks_failed() {
    // Strict path (Paused origin): unexpected drop, not
    // shutdown — must remain fatal.
    let _shutdown_lock = crate::standalone::SHUTDOWN_TEST_LOCK
        .lock()
        .expect("shutdown test lock");
    let _shutdown = ShutdownRestore::capture();
    SHUTDOWN.store(false, Ordering::Release);
    let backend = SharedBackendStatus::new();
    observe_stream_state(
        "capture",
        StreamState::Paused,
        StreamState::Unconnected,
        &backend,
    );
    assert!(backend.is_failed());
    assert!(backend.failure().is_some());
}

#[test]
fn observe_initial_unconnected_transition_is_not_fatal() {
    let backend = SharedBackendStatus::new();
    observe_stream_state(
        "capture",
        StreamState::Unconnected,
        StreamState::Connecting,
        &backend,
    );
    assert!(!backend.is_failed());
    assert_eq!(backend.state(), BackendState::Starting);
}

#[test]
fn observe_streaming_transition_marks_running() {
    let backend = SharedBackendStatus::new();
    observe_stream_state(
        "playback",
        StreamState::Paused,
        StreamState::Streaming,
        &backend,
    );
    observe_stream_state(
        "capture",
        StreamState::Paused,
        StreamState::Streaming,
        &backend,
    );
    assert_eq!(backend.state(), BackendState::Running);
    assert!(!backend.is_failed());
}

#[test]
fn observe_pause_transition_is_transient() {
    let backend = SharedBackendStatus::new();
    backend.mark_running();
    observe_stream_state(
        "capture",
        StreamState::Streaming,
        StreamState::Paused,
        &backend,
    );
    assert!(!backend.is_failed());
    assert_eq!(backend.state(), BackendState::Starting);
}

#[test]
fn failure_detection_terminates_control_loop_within_sla() {
    // A fatal backend failure must be observed by
    // the control loop and lead to teardown + error return within < 200 ms —
    // zero zombie processes. This mirrors the exact poll pattern of the main
    // control loop in `run.rs` (SHUTDOWN condition + `is_failed` fast-path).
    let _shutdown_lock = crate::standalone::SHUTDOWN_TEST_LOCK
        .lock()
        .expect("shutdown test lock");
    let _shutdown = ShutdownRestore::capture();
    let backend = Arc::new(SharedBackendStatus::new());
    let loop_handle = {
        let backend = Arc::clone(&backend);
        std::thread::spawn(move || {
            let started = Instant::now();
            while !SHUTDOWN.load(Ordering::Acquire) {
                if backend.is_failed() {
                    return started.elapsed();
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            started.elapsed()
        })
    };

    // Let the loop run a few iterations, then kill the backend.
    std::thread::sleep(Duration::from_millis(20));
    backend.mark_failed("capture", "daemon restart");

    let detection_latency = loop_handle.join().expect("control-loop worker panicked");
    assert!(
        detection_latency < Duration::from_millis(200),
        "fail-fast detection exceeded the 200 ms acceptance SLA: {detection_latency:?}"
    );
    assert_eq!(
        backend.failure(),
        Some(("capture", "daemon restart".to_string()))
    );
}

#[test]
fn concurrent_transitions_never_leak_incoherent_snapshots() {
    // Concurrent `mark_failed` /
    // `mark_running` / `mark_degraded` / `begin_reconnect` writers must never
    // produce an internally inconsistent snapshot. This test catches the
    // check-then-act race where an in-flight `mark_running` could overwrite a
    // `Failed` state while the failure flag was already published
    // (`failed == true` with `state == Running`).
    let backend = Arc::new(SharedBackendStatus::new());
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let violation = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let mut workers = Vec::new();
    for w in 0..8 {
        let backend = Arc::clone(&backend);
        let stop = Arc::clone(&stop);
        workers.push(std::thread::spawn(move || {
            let mut iter = 0u64;
            while !stop.load(Ordering::Acquire) {
                match (w + iter as usize) % 6 {
                    0 => backend.mark_failed("capture", "simulated daemon restart"),
                    1 => backend.mark_running(),
                    2 => backend.mark_degraded("simulated SPA violation"),
                    3 => backend.begin_reconnect(1, 3, Duration::from_millis(1)),
                    4 => {
                        let _ = backend.state();
                    }
                    _ => {
                        let _ = backend.failure();
                    }
                }
                iter += 1;
            }
        }));
    }

    let checker = {
        let backend = Arc::clone(&backend);
        let stop = Arc::clone(&stop);
        let violation = Arc::clone(&violation);
        std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                if !backend.snapshot().invariants_hold() {
                    violation.store(true, Ordering::Release);
                    break;
                }
                std::thread::yield_now();
            }
        })
    };

    std::thread::sleep(Duration::from_millis(500));
    stop.store(true, Ordering::Release);
    for w in workers {
        w.join().expect("transition worker panicked");
    }
    checker.join().expect("snapshot checker panicked");

    assert!(
        !violation.load(Ordering::Acquire),
        "concurrent transitions produced an incoherent status snapshot"
    );
    assert!(
        backend.snapshot().invariants_hold(),
        "final status snapshot is incoherent"
    );
}

#[test]
fn single_stream_format_ok_does_not_unmute_or_mark_both_active() {
    let rt = Arc::new(RtStatusFlags::default());
    let backend = SharedBackendStatus::with_rt_status(rt.clone());
    let stream_status = backend.stream_status();
    stream_status.capture_format_ok.store(0, Ordering::Relaxed);
    stream_status.playback_format_ok.store(0, Ordering::Relaxed);

    // Case 1: Capture valid format, playback not-yet-ok
    output_pw::mark_format_contract_ok(stream_status, "capture");
    backend.set_stream_active("capture", true);

    // Audio MUST remain muted until all 4 conditions (capture_format_ok, playback_format_ok, capture_active, playback_active) are met
    assert!(!stream_status.is_audio_unmuted());
    assert_ne!(backend.state(), BackendState::Running);

    // Case 2: Playback valid format, capture not-yet-ok
    let rt2 = Arc::new(RtStatusFlags::default());
    let backend2 = SharedBackendStatus::with_rt_status(rt2.clone());
    let stream_status2 = backend2.stream_status();
    stream_status2.capture_format_ok.store(0, Ordering::Relaxed);
    stream_status2
        .playback_format_ok
        .store(0, Ordering::Relaxed);
    output_pw::mark_format_contract_ok(stream_status2, "playback");
    backend2.set_stream_active("playback", true);

    assert!(!stream_status2.is_audio_unmuted());
    assert_ne!(backend2.state(), BackendState::Running);

    // Case 3: Both format contracts ok AND both streams active -> is_audio_unmuted becomes true and state becomes Running
    output_pw::mark_format_contract_ok(stream_status, "playback");
    backend.set_stream_active("playback", true);

    assert!(stream_status.is_audio_unmuted());
    assert_eq!(backend.state(), BackendState::Running);
}

#[test]
fn invalid_stream_format_rejection_prevents_unmute() {
    let rt = Arc::new(RtStatusFlags::default());
    let backend = SharedBackendStatus::with_rt_status(rt.clone());
    let stream_status = backend.stream_status();

    // Valid capture format & active stream
    output_pw::mark_format_contract_ok(stream_status, "capture");
    backend.set_stream_active("capture", true);

    // Rejected/invalid playback format
    output_pw::reject_negotiated_format_violation(
        &rt,
        stream_status,
        "playback",
        output_pw::ContractViolation::NotStereo(1),
    );
    backend.set_stream_active("playback", true);

    // Audio must stay muted if playback format is invalid
    assert!(!stream_status.is_audio_unmuted());

    // Inverse: valid playback format & active stream, rejected capture format
    let rt2 = Arc::new(RtStatusFlags::default());
    let backend2 = SharedBackendStatus::with_rt_status(rt2.clone());
    let stream_status2 = backend2.stream_status();

    output_pw::mark_format_contract_ok(stream_status2, "playback");
    backend2.set_stream_active("playback", true);
    output_pw::reject_negotiated_format_violation(
        &rt2,
        stream_status2,
        "capture",
        output_pw::ContractViolation::NotStereo(1),
    );
    backend2.set_stream_active("capture", true);

    assert!(!stream_status2.is_audio_unmuted());
}

#[test]
fn stream_active_transitions_propagate_to_rt_latches_four_conditions() {
    let _shutdown_lock = crate::standalone::SHUTDOWN_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let rt = Arc::new(RtStatusFlags::default());
    let backend = SharedBackendStatus::with_rt_status(rt.clone());
    let stream_status = backend.stream_status();

    // Formats negotiated as valid F32P planar stereo
    output_pw::mark_format_contract_ok(stream_status, "capture");
    output_pw::mark_format_contract_ok(stream_status, "playback");

    // Initially streams are not streaming yet -> muted
    assert_eq!(stream_status.capture_active.load(Ordering::Acquire), 0);
    assert_eq!(stream_status.playback_active.load(Ordering::Acquire), 0);
    assert!(!stream_status.is_audio_unmuted());

    // Condition 1: Connect / Stream (Streaming)
    observe_stream_state(
        "capture",
        StreamState::Paused,
        StreamState::Streaming,
        &backend,
    );
    assert_eq!(stream_status.capture_active.load(Ordering::Acquire), 1);
    assert_eq!(stream_status.playback_active.load(Ordering::Acquire), 0);
    assert!(!stream_status.is_audio_unmuted()); // Still muted because playback not streaming yet

    observe_stream_state(
        "playback",
        StreamState::Paused,
        StreamState::Streaming,
        &backend,
    );
    assert_eq!(stream_status.playback_active.load(Ordering::Acquire), 1);
    assert_eq!(backend.state(), BackendState::Running);
    assert!(
        stream_status.is_audio_unmuted(),
        "Both streams streaming + format ok -> unmuted"
    );

    // Condition 2: Disconnect / Pause (e.g. node switch or stream pause)
    observe_stream_state(
        "capture",
        StreamState::Streaming,
        StreamState::Paused,
        &backend,
    );
    assert_eq!(
        stream_status.capture_active.load(Ordering::Acquire),
        0,
        "Capture pause sets latch to 0"
    );
    assert!(
        !stream_status.is_audio_unmuted(),
        "Stream pause immediately mutes RT audio"
    );
    assert_eq!(backend.state(), BackendState::Starting);

    // Resuming streaming restores RT unmuting
    observe_stream_state(
        "capture",
        StreamState::Paused,
        StreamState::Streaming,
        &backend,
    );
    assert_eq!(stream_status.capture_active.load(Ordering::Acquire), 1);
    assert!(
        stream_status.is_audio_unmuted(),
        "Resume restores unmuted audio"
    );
    assert_eq!(backend.state(), BackendState::Running);

    // Condition 3: Disconnect & Bounded Reconnect Cycle
    observe_stream_state(
        "capture",
        StreamState::Streaming,
        StreamState::Unconnected,
        &backend,
    );
    assert_eq!(stream_status.capture_active.load(Ordering::Acquire), 0);
    assert!(!stream_status.is_audio_unmuted());
    assert!(backend.is_failed());

    backend.begin_reconnect(1, 3, Duration::from_millis(100));
    assert_eq!(stream_status.capture_active.load(Ordering::Acquire), 0);
    assert_eq!(stream_status.playback_active.load(Ordering::Acquire), 0);
    assert!(
        !stream_status.is_audio_unmuted(),
        "Audio stays muted while reconnecting"
    );

    // Reconnection establishes streams again
    observe_stream_state(
        "capture",
        StreamState::Paused,
        StreamState::Streaming,
        &backend,
    );
    observe_stream_state(
        "playback",
        StreamState::Paused,
        StreamState::Streaming,
        &backend,
    );
    assert_eq!(stream_status.capture_active.load(Ordering::Acquire), 1);
    assert_eq!(stream_status.playback_active.load(Ordering::Acquire), 1);
    assert!(
        stream_status.is_audio_unmuted(),
        "Reconnected streams restore unmuted audio"
    );
    assert_eq!(backend.state(), BackendState::Running);

    // Condition 4: Fatal Stream Failure / Error
    observe_stream_state(
        "playback",
        StreamState::Streaming,
        StreamState::Error("Fatal PipeWire node failure".to_string()),
        &backend,
    );
    assert_eq!(
        stream_status.playback_active.load(Ordering::Acquire),
        0,
        "Error sets playback latch to 0"
    );
    assert!(
        !stream_status.is_audio_unmuted(),
        "Error mutes audio immediately"
    );
    assert!(backend.is_failed());
}

#[test]
fn wakeup_notifies_on_state_transitions() {
    let mut backend = SharedBackendStatus::new();
    let wakeup = crate::standalone::pw_host::wakeup::ControlPlaneWakeup::new();
    backend.bind_wakeup(wakeup.clone());

    // Spawn a worker thread to trigger state change after 20ms
    let backend_arc = Arc::new(backend);
    let backend_cloned = backend_arc.clone();

    let start = Instant::now();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        backend_cloned.mark_running();
    });

    // Control plane waits up to 500ms, should wake up around 20ms
    let notified = wakeup.wait_timeout(Duration::from_millis(500));
    let elapsed = start.elapsed();

    assert!(notified, "Wakeup must report true when notified");
    assert!(
        elapsed < Duration::from_millis(250),
        "Wakeup must wake immediately upon state transition (elapsed: {elapsed:?})"
    );
    assert_eq!(backend_arc.state(), BackendState::Running);

    handle.join().unwrap();
}

#[test]
fn teardown_guard_sets_and_clears_latch() {
    let backend = SharedBackendStatus::new();
    assert!(!backend.is_teardown_in_progress());

    {
        let _guard = backend.enter_teardown();
        assert!(backend.is_teardown_in_progress());
    }
    assert!(!backend.is_teardown_in_progress());

    // Panic unwinding safety: guard must clear the latch even if a panic unwinds.
    let backend_arc = Arc::new(SharedBackendStatus::new());
    let b_clone = backend_arc.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = b_clone.enter_teardown();
        assert!(b_clone.is_teardown_in_progress());
        panic!("simulated panic inside teardown");
    }));
    assert!(result.is_err());
    assert!(!backend_arc.is_teardown_in_progress());
}

#[test]
fn observe_unconnected_during_teardown_is_ignored_and_does_not_mark_failed() {
    let _shutdown_lock = crate::standalone::SHUTDOWN_TEST_LOCK
        .lock()
        .expect("shutdown test lock");
    let _shutdown = ShutdownRestore::capture();
    SHUTDOWN.store(false, Ordering::Release);

    let backend = SharedBackendStatus::new();
    backend.mark_running();

    // With teardown latch raised:
    let guard = backend.enter_teardown();
    assert!(backend.is_teardown_in_progress());

    // Stream disconnects (e.g. peer stream destroyed during teardown/reconnect)
    observe_stream_state(
        "playback",
        StreamState::Streaming,
        StreamState::Unconnected,
        &backend,
    );

    // Must NOT mark the backend as failed!
    assert!(
        !backend.is_failed(),
        "teardown in progress must suppress spurious Unconnected failure"
    );
    assert_eq!(backend.failure(), None);

    drop(guard);
    assert!(!backend.is_teardown_in_progress());

    // Contrast: without teardown latch, an unexpected Unconnected disconnect marks failed
    observe_stream_state(
        "playback",
        StreamState::Streaming,
        StreamState::Unconnected,
        &backend,
    );
    assert!(
        backend.is_failed(),
        "disconnect outside teardown/shutdown must mark failed"
    );
    assert!(backend.failure().is_some());
}

#[test]
fn observe_error_during_teardown_still_marks_failed() {
    let _shutdown_lock = crate::standalone::SHUTDOWN_TEST_LOCK
        .lock()
        .expect("shutdown test lock");
    let _shutdown = ShutdownRestore::capture();
    SHUTDOWN.store(false, Ordering::Release);

    let backend = SharedBackendStatus::new();
    let _guard = backend.enter_teardown();

    // Rollback / safety invariant: a genuine StreamState::Error must never be
    // suppressed by the teardown latch.
    observe_stream_state(
        "capture",
        StreamState::Streaming,
        StreamState::Error("fatal hardware failure".into()),
        &backend,
    );

    assert!(
        backend.is_failed(),
        "StreamState::Error must always mark failed even during teardown"
    );
    assert_eq!(
        backend.failure(),
        Some(("capture", "fatal hardware failure".to_string()))
    );
}

#[test]
fn format_restoration_transitions_degraded_to_running_when_both_active_and_valid() {
    let backend = SharedBackendStatus::new();
    backend.set_stream_active("capture", true);
    backend.set_stream_active("playback", true);
    assert_eq!(backend.state(), BackendState::Running);
    assert!(backend.is_running());

    // Format violation on capture stream degrades backend and mutes audio
    crate::standalone::pw_host::output_pw::reject_negotiated_format_violation(
        &RtStatusFlags::default(),
        backend.stream_status(),
        "capture",
        crate::standalone::pw_host::output_pw::ContractViolation::NotStereo(1),
    );
    backend.mark_degraded("SPA format contract violated on capture stream");
    assert!(matches!(backend.state(), BackendState::Degraded { .. }));
    assert!(!backend.is_running());

    // Valid format renegotiation on capture recovers the backend to Running
    backend.mark_format_ok("capture");
    assert_eq!(backend.state(), BackendState::Running);
    assert!(backend.is_running());
}

#[test]
fn format_restoration_transitions_degraded_to_starting_when_streams_not_both_active() {
    let backend = SharedBackendStatus::new();
    backend.set_stream_active("capture", true);
    backend.set_stream_active("playback", false);
    assert_eq!(backend.state(), BackendState::Starting);

    // Format violation while starting
    crate::standalone::pw_host::output_pw::reject_negotiated_format_violation(
        &RtStatusFlags::default(),
        backend.stream_status(),
        "capture",
        crate::standalone::pw_host::output_pw::ContractViolation::NotStereo(1),
    );
    backend.mark_degraded("format violation");
    assert!(matches!(backend.state(), BackendState::Degraded { .. }));

    // Format recovered, but playback is not streaming yet -> transitions to Starting, not Running
    backend.mark_format_ok("capture");
    assert_eq!(backend.state(), BackendState::Starting);
    assert!(!backend.is_running());

    // When playback connects, now transitions to Running
    backend.set_stream_active("playback", true);
    assert_eq!(backend.state(), BackendState::Running);
    assert!(backend.is_running());
}

#[test]
fn single_stream_format_ok_remains_degraded_if_other_format_invalid() {
    let backend = SharedBackendStatus::new();
    backend.set_stream_active("capture", true);
    backend.set_stream_active("playback", true);

    // Both streams suffer format violations
    crate::standalone::pw_host::output_pw::reject_negotiated_format_violation(
        &RtStatusFlags::default(),
        backend.stream_status(),
        "capture",
        crate::standalone::pw_host::output_pw::ContractViolation::NotStereo(1),
    );
    crate::standalone::pw_host::output_pw::reject_negotiated_format_violation(
        &RtStatusFlags::default(),
        backend.stream_status(),
        "playback",
        crate::standalone::pw_host::output_pw::ContractViolation::NotAudioRaw,
    );
    backend.mark_degraded("both streams violated");
    assert!(matches!(backend.state(), BackendState::Degraded { .. }));

    // Capture recovers first, but playback is still invalid -> remains Degraded
    backend.mark_format_ok("capture");
    assert!(matches!(backend.state(), BackendState::Degraded { .. }));
    assert!(!backend.is_running());

    // Playback recovers -> both valid and active -> transitions to Running
    backend.mark_format_ok("playback");
    assert_eq!(backend.state(), BackendState::Running);
    assert!(backend.is_running());
}

#[test]
fn failed_state_is_sticky_and_ignores_format_ok() {
    let backend = SharedBackendStatus::new();
    backend.mark_failed("capture", "daemon disconnected");
    assert!(backend.is_failed());

    // Neither format recovery nor stream active can overwrite terminal Failed
    backend.mark_format_ok("capture");
    backend.set_stream_active("capture", true);
    backend.set_stream_active("playback", true);
    assert!(backend.is_failed());
    assert!(matches!(backend.state(), BackendState::Failed { .. }));
}

#[test]
fn t11_1_v39_mark_failed_preserves_first_terminal_cause() {
    let backend = SharedBackendStatus::new();
    backend.mark_failed("capture", "primary failure");
    backend.mark_failed("playback", "secondary late failure");

    assert!(backend.is_failed());
    assert_eq!(
        backend.failure(),
        Some(("capture", "primary failure".to_string()))
    );
    assert_eq!(
        backend.state(),
        BackendState::Failed {
            stream: "capture",
            reason: "primary failure".into(),
        }
    );
}
