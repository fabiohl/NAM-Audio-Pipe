// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Unit tests for the RAII recording worker guard and the observable join:
//! premature-drop cleanup, formal join-result inspection (worker error, panic,
//! timeout) and the ordered StreamStop → sender drop → bounded join teardown.

use super::*;
use crate::recording::buffer::{
    AudioMetadata, ControlPayload, OVERRUN_COUNT, OVERRUN_FRAMES_COUNT, overrun_count_lock,
};
use crate::recording::transport::{RecordingReceiver, RecordingSender, create_recording_transport};
use crate::standalone::exit::ExitKind;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

/// Runs `f` with the process-wide overrun counters pinned to zero (under the
/// test-only `OVERRUN_COUNT_LOCK` that serializes mutation of the globals), so
/// assertions on `Success` vs `SuccessWithLoss` are deterministic regardless of
/// parallel overrun-accounting tests in the same `--lib` binary.
fn with_zeroed_overruns<R>(f: impl FnOnce() -> R) -> R {
    let _guard = overrun_count_lock();
    OVERRUN_COUNT.store(0, Ordering::Relaxed);
    OVERRUN_FRAMES_COUNT.store(0, Ordering::Relaxed);
    let result = f();
    OVERRUN_COUNT.store(0, Ordering::Relaxed);
    OVERRUN_FRAMES_COUNT.store(0, Ordering::Relaxed);
    result
}

fn dummy_meta() -> AudioMetadata {
    AudioMetadata {
        sample_rate: 48000.0,
        bit_depth: 32,
        channels: 2,
    }
}

#[test]
fn push_stream_stop_succeeds_when_capacity_frees() {
    // A single-slot control channel pre-filled with a Metadata: the retry loop
    // must land the StreamStop as soon as the consumer frees the slot.
    let (control_p, mut control_c) = crate::recording::buffer::create_control_ring_buffer(1);
    let mut sender = RecordingSender::from_parts(Some(control_p), None);
    sender
        .control_producer_mut()
        .unwrap()
        .push(ControlPayload::Metadata {
            seq: 1,
            meta: dummy_meta(),
        })
        .unwrap();

    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        let _ = control_c.pop();
    });

    push_stream_stop(&mut sender, Duration::from_millis(200));
    handle.join().unwrap();
}

#[test]
fn push_stream_stop_times_out_when_ring_stays_full() {
    // A single-slot control channel with no consumer: the bounded retry must
    // give up at the timeout — never spin forever.
    let (control_p, _control_c) = crate::recording::buffer::create_control_ring_buffer(1);
    let mut sender = RecordingSender::from_parts(Some(control_p), None);
    sender
        .control_producer_mut()
        .unwrap()
        .push(ControlPayload::Metadata {
            seq: 1,
            meta: dummy_meta(),
        })
        .unwrap();

    let start = std::time::Instant::now();
    push_stream_stop(&mut sender, Duration::from_millis(30));
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(30),
        "retry returned before the timeout ({elapsed:?})"
    );
    assert!(
        elapsed < Duration::from_millis(200),
        "retry blocked past the bounded timeout ({elapsed:?})"
    );
}

#[test]
fn join_recording_io_returns_success_promptly_when_thread_finishes() {
    let mut handle = Some(std::thread::spawn(|| Ok(())));
    let start = std::time::Instant::now();
    let outcome = join_recording_io(&mut handle, Duration::from_secs(5));
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "join must return promptly for a finished thread"
    );
    assert!(matches!(outcome, RecordingWorkerOutcome::Success));
    assert!(
        handle.is_none(),
        "a joined handle must be consumed from the slot"
    );
}

#[test]
fn join_recording_io_captures_worker_error() {
    let mut handle = Some(std::thread::spawn(|| {
        anyhow::Result::<()>::Err(anyhow::anyhow!("ENOSPC while writing audio block"))
    }));
    let outcome = join_recording_io(&mut handle, Duration::from_secs(5));
    match &outcome {
        RecordingWorkerOutcome::Failed { reason } => {
            assert!(
                reason.contains("ENOSPC"),
                "the error chain must be preserved: {reason}"
            );
        }
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[test]
fn join_recording_io_captures_panic_payload() {
    let mut handle = Some(std::thread::spawn(|| -> anyhow::Result<()> {
        panic!("boom in the recording worker");
    }));
    let outcome = join_recording_io(&mut handle, Duration::from_secs(5));
    match &outcome {
        RecordingWorkerOutcome::Panicked { message } => {
            assert!(
                message.contains("boom in the recording worker"),
                "the panic message must be preserved: {message}"
            );
        }
        other => panic!("expected Panicked, got {other:?}"),
    }
}

#[test]
fn join_recording_io_times_out_and_never_reports_success() {
    let mut handle = Some(std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(500));
        Ok(())
    }));
    let start = std::time::Instant::now();
    let outcome = join_recording_io(&mut handle, Duration::from_millis(50));
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(50),
        "join returned before the timeout ({elapsed:?})"
    );
    assert!(
        elapsed < Duration::from_millis(450),
        "join blocked past the bounded timeout ({elapsed:?})"
    );
    assert!(
        matches!(
            &outcome,
            RecordingWorkerOutcome::TimedOut { timeout } if *timeout == Duration::from_millis(50)
        ),
        "expected TimedOut, got {outcome:?}"
    );
}

/// Spawns a mock "disk worker" that records how it terminated: `1` on the
/// `StreamStop` token, `2` on sender drop + drained channels, `0` on deadline.
/// Returns `Ok(())` on every exit path so only the termination *reason* is
/// observable.
fn spawn_mock_recording_worker(
    mut receiver: RecordingReceiver,
    exit_reason: Arc<AtomicU8>,
) -> std::thread::JoinHandle<anyhow::Result<()>> {
    std::thread::Builder::new()
        .name("guard-mock-recording-io".into())
        .spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let RecordingReceiver { control, pool, .. } = &mut receiver;
            loop {
                match control.pop() {
                    Ok(ControlPayload::StreamStop) => {
                        exit_reason.store(1, Ordering::Release);
                        break;
                    }
                    Ok(_) => {}
                    Err(_)
                        if control.is_abandoned()
                            && pool.work_is_abandoned()
                            && pool.work_is_empty() =>
                    {
                        exit_reason.store(2, Ordering::Release);
                        break;
                    }
                    Err(_) => {
                        if std::time::Instant::now() >= deadline {
                            exit_reason.store(0, Ordering::Release);
                            break;
                        }
                        std::thread::yield_now();
                    }
                }
            }
            Ok(())
        })
        .expect("spawn mock recording worker")
}

#[test]
fn shutdown_pushes_stream_stop_then_drops_producer_and_joins() {
    with_zeroed_overruns(|| {
        let (sender, receiver) = create_recording_transport();
        let exit_reason = Arc::new(AtomicU8::new(0));

        // Ordering contract: StreamStop first, sender drop second, bounded
        // join last. On an empty control channel the token lands immediately,
        // so the worker must terminate on it (reason 1) and the join must
        // return promptly — a join-before-drop bug would block the mock forever.
        let worker = spawn_mock_recording_worker(receiver, Arc::clone(&exit_reason));
        let guard = RecordingWorkerGuard::new(worker, Some(sender), None);
        let start = std::time::Instant::now();
        let outcome = guard.shutdown();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "shutdown must return promptly"
        );

        assert!(matches!(outcome, RecordingWorkerOutcome::Success));
        assert_eq!(
            exit_reason.load(Ordering::Acquire),
            1,
            "worker must terminate on the StreamStop token"
        );
    });
}

#[test]
fn shutdown_skips_stream_stop_after_failure_but_still_drops_producer() {
    with_zeroed_overruns(|| {
        let (sender, receiver) = create_recording_transport();
        let failed = Arc::new(AtomicBool::new(true));
        let exit_reason = Arc::new(AtomicU8::new(0));

        // With a failed worker there is no consumer left: StreamStop must be
        // skipped (a full channel would never drain) but the sender must still be
        // dropped, arming the abandoned+drained terminal condition.
        let worker = spawn_mock_recording_worker(receiver, Arc::clone(&exit_reason));
        let guard = RecordingWorkerGuard::new(worker, Some(sender), Some(failed));
        let start = std::time::Instant::now();
        let outcome = guard.shutdown();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "shutdown must return promptly"
        );

        assert!(matches!(outcome, RecordingWorkerOutcome::Success));
        assert_eq!(
            exit_reason.load(Ordering::Acquire),
            2,
            "worker must terminate via the sender drop + drained channels"
        );
    });
}

/// A clean join with ring overruns counted on the capture path must surface
/// as `SuccessWithLoss` with the exact block/frame counts — never as a
/// pristine `Success` — and the exit code must be non-zero.
#[test]
fn shutdown_reports_success_with_loss_when_overruns_were_counted() {
    with_zeroed_overruns(|| {
        let (sender, receiver) = create_recording_transport();
        let exit_reason = Arc::new(AtomicU8::new(0));

        // Simulate the RT producer's per-session fail-closed telemetry.
        if let Some(loss) = sender.loss_counters() {
            loss.record(7, 2560);
        }

        let worker = spawn_mock_recording_worker(receiver, Arc::clone(&exit_reason));
        let guard = RecordingWorkerGuard::new(worker, Some(sender), None);
        let outcome = guard.shutdown();

        assert_eq!(
            outcome,
            RecordingWorkerOutcome::SuccessWithLoss {
                blocks: 7,
                frames: 2560,
            },
            "a clean join with overruns must become SuccessWithLoss"
        );
        assert_eq!(
            outcome.exit_code(),
            ExitKind::Recording.code(),
            "SuccessWithLoss must map to the recording failure class"
        );
        assert_eq!(
            exit_reason.load(Ordering::Acquire),
            1,
            "worker must terminate on the StreamStop token"
        );
    });
}

#[test]
fn separate_recording_sessions_do_not_mix_loss_counters() {
    with_zeroed_overruns(|| {
        let (sender_a, receiver_a) = create_recording_transport();
        let (sender_b, receiver_b) = create_recording_transport();
        let exit_a = Arc::new(AtomicU8::new(0));
        let exit_b = Arc::new(AtomicU8::new(0));

        sender_a.record_overrun(128);
        let worker_a = spawn_mock_recording_worker(receiver_a, exit_a);
        let worker_b = spawn_mock_recording_worker(receiver_b, exit_b);
        let guard_a = RecordingWorkerGuard::new(worker_a, Some(sender_a), None);
        let guard_b = RecordingWorkerGuard::new(worker_b, Some(sender_b), None);

        assert_eq!(
            guard_a.shutdown(),
            RecordingWorkerOutcome::SuccessWithLoss {
                blocks: 1,
                frames: 128,
            }
        );
        assert_eq!(guard_b.shutdown(), RecordingWorkerOutcome::Success);
    });
}

/// A clean join where a pool slot was leaked (acquired and dropped without
/// publishing, e.g. on publish() == false or pool work ring backpressure) must surface
/// as `SuccessWithLoss` — never as a pristine `Success` — and the exit code must be non-zero.
#[test]
fn shutdown_reports_success_with_loss_when_pool_slot_was_leaked() {
    with_zeroed_overruns(|| {
        let (mut sender, receiver) = create_recording_transport();
        let exit_reason = Arc::new(AtomicU8::new(0));

        // Acquire a slot from the pool and drop it without publishing:
        // this simulates slot leak / publish failure.
        let slot = sender
            .pool_producer_mut()
            .expect("expected pool transport")
            .try_acquire()
            .unwrap();
        drop(slot);

        assert_eq!(sender.leaked_slots(), 1);

        let worker = spawn_mock_recording_worker(receiver, Arc::clone(&exit_reason));
        let guard = RecordingWorkerGuard::new(worker, Some(sender), None);
        assert_eq!(guard.leaked_slots(), 1);

        let outcome = guard.shutdown();

        assert_eq!(
            outcome,
            RecordingWorkerOutcome::SuccessWithLoss {
                blocks: 1,
                frames: 0,
            },
            "a clean join with leaked pool slots must become SuccessWithLoss"
        );
        assert_eq!(
            outcome.exit_code(),
            ExitKind::Recording.code(),
            "SuccessWithLoss must map to the recording failure class"
        );
        assert_eq!(
            exit_reason.load(Ordering::Acquire),
            1,
            "worker must terminate on the StreamStop token"
        );
    });
}

/// A clean join with zero overruns keeps `Success` — the baseline policy is
/// unchanged and the exit code stays 0.
#[test]
fn shutdown_with_zero_overruns_stays_success() {
    with_zeroed_overruns(|| {
        let (sender, receiver) = create_recording_transport();
        let exit_reason = Arc::new(AtomicU8::new(0));

        let worker = spawn_mock_recording_worker(receiver, Arc::clone(&exit_reason));
        let guard = RecordingWorkerGuard::new(worker, Some(sender), None);
        let outcome = guard.shutdown();

        assert_eq!(
            outcome,
            RecordingWorkerOutcome::Success,
            "zero overruns must keep the outcome a clean Success"
        );
        assert_eq!(
            outcome.exit_code(),
            0,
            "a lossless recording keeps exit code 0"
        );
    });
}

/// Acceptance — induced abort during host initialization must produce a
/// clean shutdown: a premature `Drop` (the equivalent of an early `?` return
/// or a panic unwinding in `run_pipewire_host` before the explicit shutdown
/// path) signals the worker and joins it with a bounded timeout, leaving no
/// zombie thread behind.
#[test]
fn premature_drop_signals_termination_and_joins_cleanly() {
    let (sender, receiver) = create_recording_transport();
    let exit_reason = Arc::new(AtomicU8::new(0));

    let worker = spawn_mock_recording_worker(receiver, Arc::clone(&exit_reason));
    let start = std::time::Instant::now();
    {
        let guard = RecordingWorkerGuard::new(worker, Some(sender), None);
        // Premature drop — simulates the host failing before the shutdown path.
        drop(guard);
    }
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "premature drop must not block past the bounded teardown"
    );
    assert_eq!(
        exit_reason.load(Ordering::Acquire),
        1,
        "the worker must be terminated by the guard's StreamStop signal"
    );
}

#[test]
fn premature_drop_with_failed_worker_still_terminates_via_producer_drop() {
    let (sender, receiver) = create_recording_transport();
    let failed = Arc::new(AtomicBool::new(true));
    let exit_reason = Arc::new(AtomicU8::new(0));

    let worker = spawn_mock_recording_worker(receiver, Arc::clone(&exit_reason));
    {
        let guard = RecordingWorkerGuard::new(worker, Some(sender), Some(failed));
        drop(guard);
    }
    assert_eq!(
        exit_reason.load(Ordering::Acquire),
        2,
        "a failed worker must still be terminated by the sender drop"
    );
}

/// Proves the run.rs plumbing contract: the guard exposes a stable sender
/// slot that the RT callback (simulated here as the test) can push into, and
/// the same guard still owns the channel for the shutdown path.
#[test]
fn sender_slot_is_a_stable_mut_slot() {
    let (sender, mut receiver) = create_recording_transport();
    let worker = std::thread::spawn(|| {
        // Stand-in for the real worker: outlives the push below and exits
        // cleanly on its own — only the slot plumbing is under test here.
        std::thread::sleep(Duration::from_millis(20));
        anyhow::Result::<()>::Ok(())
    });

    let mut guard = RecordingWorkerGuard::new(worker, Some(sender), None);
    let slot = guard.sender_slot();
    assert!(
        slot.try_push_metadata(dummy_meta()),
        "push through the guard's sender slot must succeed"
    );

    match receiver.control_consumer_mut().pop() {
        Ok(ControlPayload::Metadata { .. }) => {}
        other => panic!("expected the pushed metadata, got {other:?}"),
    }
}

#[test]
fn outcome_display_is_non_empty_for_all_variants() {
    for outcome in [
        RecordingWorkerOutcome::Success,
        RecordingWorkerOutcome::SuccessWithLoss {
            blocks: 7,
            frames: 2560,
        },
        RecordingWorkerOutcome::Failed {
            reason: "EIO".into(),
        },
        RecordingWorkerOutcome::Panicked {
            message: "boom".into(),
        },
        RecordingWorkerOutcome::TimedOut {
            timeout: Duration::from_secs(5),
        },
    ] {
        let rendered = format!("{outcome}");
        assert!(!rendered.is_empty(), "Display must be informative");
    }
}

/// Fills the silence-marker credits with markers the consumer has not popped,
/// so any further flush of pending silence is refused.
fn saturate_silence_markers(sender: &mut RecordingSender) {
    use crate::recording::pool::{MAX_SILENCE_FRAMES, MAX_SILENCE_MARKERS_IN_FLIGHT};
    for _ in 0..MAX_SILENCE_MARKERS_IN_FLIGHT {
        assert!(sender.try_push_silence(MAX_SILENCE_FRAMES as usize));
    }
}

/// A consumer that never drains the pool makes the stop token undeliverable.
/// The silence left pending must surface as frame loss, not as `Success`.
#[test]
fn teardown_counts_silence_left_unpublished_when_stop_times_out() {
    with_zeroed_overruns(|| {
        let (mut sender, _receiver) = create_recording_transport();
        saturate_silence_markers(&mut sender);
        assert!(sender.try_push_silence(1000));

        let mut handle: Option<JoinHandle<anyhow::Result<()>>> = None;
        let loss = sender.loss_counters();
        let mut slot = Some(sender);
        let (outcome, leaked) = teardown(&mut handle, &mut slot, None);
        assert_eq!(
            classify_loss(outcome, leaked, loss.as_deref()),
            RecordingWorkerOutcome::SuccessWithLoss {
                blocks: 1,
                frames: 1000,
            }
        );
    });
}

/// A consumer that frees capacity before the stop deadline keeps the pending
/// silence: every frame reaches the pool and nothing is accounted as loss.
#[test]
fn teardown_preserves_silence_when_consumer_drains_before_deadline() {
    with_zeroed_overruns(|| {
        let (mut sender, receiver) = create_recording_transport();
        saturate_silence_markers(&mut sender);
        assert!(sender.try_push_silence(1000));

        let RecordingReceiver {
            control,
            mut pool,
            loss,
        } = receiver;
        let expected = 16 * u64::from(crate::recording::pool::MAX_SILENCE_FRAMES) + 1000;
        let drainer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            let mut frames = 0u64;
            while frames < expected && std::time::Instant::now() < deadline {
                match pool.try_pop() {
                    Some(item) => {
                        if item.is_silence() {
                            frames += u64::from(item.silence_frames());
                        }
                        assert!(item.release());
                    }
                    None => std::thread::yield_now(),
                }
            }
            (frames, control)
        });

        let mut handle: Option<JoinHandle<anyhow::Result<()>>> = None;
        let mut slot = Some(sender);
        let (outcome, leaked) = teardown(&mut handle, &mut slot, None);
        let (frames, _control) = drainer.join().unwrap();

        assert_eq!(frames, expected, "every pending frame must reach the pool");
        assert_eq!(
            classify_loss(outcome, leaked, Some(loss.as_ref())),
            RecordingWorkerOutcome::Success
        );
    });
}

/// A failed writer suspends enqueueing, so the pending silence is never
/// written: it must be accounted as loss instead of disappearing.
#[test]
fn teardown_with_failed_writer_accounts_pending_silence_as_loss() {
    with_zeroed_overruns(|| {
        let (mut sender, _receiver) = create_recording_transport();
        assert!(sender.try_push_silence(1000));
        let failed = AtomicBool::new(true);

        let mut handle: Option<JoinHandle<anyhow::Result<()>>> = None;
        let loss = sender.loss_counters();
        let mut slot = Some(sender);
        let (outcome, leaked) = teardown(&mut handle, &mut slot, Some(&failed));
        assert_eq!(
            classify_loss(outcome, leaked, loss.as_deref()),
            RecordingWorkerOutcome::SuccessWithLoss {
                blocks: 1,
                frames: 1000,
            }
        );
    });
}

/// Without a producer nothing was ever recorded, so teardown fabricates no loss.
#[test]
fn teardown_without_producer_reports_no_loss() {
    with_zeroed_overruns(|| {
        let mut handle: Option<JoinHandle<anyhow::Result<()>>> = None;
        let mut slot = Some(RecordingSender::none());
        let (outcome, leaked) = teardown(&mut handle, &mut slot, None);
        assert_eq!(
            classify_loss(outcome, leaked, None),
            RecordingWorkerOutcome::Success
        );
    });
}
