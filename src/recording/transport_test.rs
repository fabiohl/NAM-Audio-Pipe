// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Unit tests for recording transport: disabled sender behavior, production
//! wiring, round-trip audio delivery, exhaustion reporting, and pending barrier
//! retries.

use super::*;
use crate::recording::buffer::{CONTROL_CAPACITY, MAX_BLOCK_SIZE};

/// The `none()` sender must never accept any payload and must not claim a
/// producer (the RT closure dereferences it unconditionally when recording
/// is disabled).
#[test]
fn disabled_sender_rejects_everything() {
    let mut sender = RecordingSender::none();
    assert!(!sender.has_producer());
    assert!(!sender.try_push_metadata(AudioMetadata {
        sample_rate: 48000.0,
        bit_depth: 32,
        channels: 2,
    }));
    assert!(!sender.try_push_audio(&[0.0], &[0.0]));
    assert!(!sender.try_push_silence(64));
    assert!(!sender.try_push_stream_stop());
}

/// `create_recording_transport` must wire both halves of the pool transport.
#[test]
fn pool_transport_is_the_production_wiring() {
    let (sender, receiver) = create_recording_transport();
    assert!(sender.has_producer());
    assert!(!receiver.control.is_abandoned());
}

/// `try_push_audio` on the pool path must land in the pool slot
/// bit-for-bit and the slot must return to the free ring after release.
#[test]
fn pool_sender_audio_round_trip() {
    let (mut sender, mut receiver) = create_recording_transport();
    let RecordingReceiver { control, pool, .. } = &mut receiver;

    assert!(sender.try_push_metadata(AudioMetadata {
        sample_rate: 44100.0,
        bit_depth: 32,
        channels: 2,
    }));
    match control.pop() {
        Ok(ControlPayload::Metadata { seq, meta: m }) => {
            assert_eq!(m.sample_rate, 44100.0);
            assert_eq!(seq, 1);
        }
        other => panic!("expected Metadata, got {other:?}"),
    }

    let left = [1.0f32, 2.0, 3.0];
    let right = [-1.0f32, -2.0, -3.0];
    assert!(sender.try_push_audio(&left, &right));

    // The metadata push deposits a control barrier at the head of the pool
    // FIFO — it must surface first, marking the header-change position.
    let barrier = pool.try_pop().expect("metadata barrier");
    assert!(
        barrier.is_barrier(),
        "metadata confirmation must leave a barrier"
    );
    assert_eq!(barrier.barrier_seq(), 1);
    assert!(barrier.release());

    let in_flight = pool.try_pop().expect("published descriptor");
    assert_eq!(in_flight.block().left_slice(), &left[..]);
    assert_eq!(in_flight.block().right_slice(), &right[..]);
    assert!(in_flight.release());

    assert!(pool.work_is_empty());
    assert_eq!(
        sender.pool_producer_mut().unwrap().free_available(),
        POOL_CAPACITY
    );
}

/// `try_push_audio` must report `false` (not panic, not leak) when the
/// pool is exhausted — the caller turns that into overrun accounting.
#[test]
fn pool_sender_exhaustion_reports_false() {
    let (mut sender, mut receiver) = create_recording_transport();
    let pool = receiver.pool_consumer_mut();

    for _ in 0..POOL_CAPACITY {
        assert!(
            sender.try_push_audio(&[1.0], &[2.0]),
            "slots must be acquirable until the pool is exhausted"
        );
    }
    assert!(
        !sender.try_push_audio(&[3.0], &[4.0]),
        "an exhausted pool must report false — the RT overrun condition"
    );

    // Draining the pool returns every slot exactly once (no ABA).
    for _ in 0..POOL_CAPACITY {
        let in_flight = pool.try_pop().expect("published descriptor");
        assert!(in_flight.release());
    }
    assert_eq!(
        sender.pool_producer_mut().unwrap().free_available(),
        POOL_CAPACITY
    );
    assert_eq!(sender.pool_producer_mut().unwrap().leaked_slots(), 0);
}

/// When `try_push_barrier` fails because the pool work ring is full,
/// `pending_barrier` remembers the failed sequence number. Retrying with
/// the same metadata must NOT push duplicate metadata into the control ring,
/// and once work capacity is freed, pushing the barrier succeeds.
#[test]
fn pool_sender_pending_barrier_retry_deduplicates_metadata() {
    let (mut sender, mut receiver) = create_recording_transport();
    let RecordingReceiver { control, pool, .. } = &mut receiver;

    // Fill the work ring completely: POOL_CAPACITY audio blocks +
    // CONTROL_CAPACITY barriers + the reserved silence-marker headroom.
    for _ in 0..POOL_CAPACITY {
        assert!(sender.try_push_audio(&[0.5], &[0.5]));
    }
    for _ in 0..CONTROL_CAPACITY {
        assert!(
            sender.pool_producer_mut().unwrap().try_push_barrier(0),
            "work ring has CONTROL_CAPACITY slack for barriers"
        );
    }
    for _ in 0..crate::recording::pool::SILENCE_MARKER_RESERVE {
        assert!(
            sender.pool_producer_mut().unwrap().try_push_silence(1),
            "work ring has reserve headroom for silence markers"
        );
    }

    // Now work ring is full. try_push_metadata pushes metadata to control,
    // but fails to push barrier to work ring!
    let meta = AudioMetadata {
        sample_rate: 48000.0,
        bit_depth: 24,
        channels: 2,
    };
    assert!(
        !sender.try_push_metadata(meta),
        "must return false when pool barrier fails to push"
    );

    // Control ring holds exactly 1 metadata item with seq 1
    assert_eq!(control.slots(), 1);

    // Retrying with the SAME metadata while work ring is still full
    // must NOT push a duplicate metadata item into control!
    assert!(!sender.try_push_metadata(meta));
    assert_eq!(
        control.slots(),
        1,
        "control ring must not receive duplicate metadata on retry"
    );

    // Drain one item from the work ring to make space for the barrier
    let first_item = pool.try_pop().expect("work ring item");
    assert!(first_item.release());

    // Now retry: barrier push must succeed, confirming the metadata!
    assert!(
        sender.try_push_metadata(meta),
        "retry after freeing work ring space must succeed"
    );

    // Control ring still has exactly 1 metadata item!
    assert_eq!(control.slots(), 1);
    match control.pop() {
        Ok(ControlPayload::Metadata { seq, meta: m }) => {
            assert_eq!(seq, 1);
            assert_eq!(m.sample_rate, 48000.0);
        }
        other => panic!("expected Metadata, got {other:?}"),
    }

    // Drain remaining items from work ring:
    // (POOL_CAPACITY + CONTROL_CAPACITY - 1) items + 1 barrier
    let mut audio_count = 0;
    let mut barrier_seen = false;
    while let Some(item) = pool.try_pop() {
        if item.is_barrier() && item.barrier_seq() == 1 {
            barrier_seen = true;
        } else if !item.is_control() {
            audio_count += 1;
        }
        assert!(item.release());
    }
    assert!(audio_count <= POOL_CAPACITY);
    assert!(
        barrier_seen,
        "barrier must have been delivered to work ring"
    );
}

/// Intentional silence is coalesced on the RT side (no descriptor per
/// quantum) and flushed before the next audio block, preserving stream order.
#[test]
fn silence_is_coalesced_and_flushed_before_audio() {
    let (mut sender, mut receiver) = create_recording_transport();
    let pool = receiver.pool_consumer_mut();

    assert!(sender.try_push_silence(10_000));
    assert!(
        pool.try_pop().is_none(),
        "below the coalescing threshold no descriptor must be published"
    );

    assert!(sender.try_push_audio(&[0.5, -0.5], &[0.25, -0.25]));
    let first = pool.try_pop().expect("silence descriptor");
    assert!(first.is_silence());
    assert_eq!(first.silence_frames(), 10_000);
    assert!(first.release());

    let second = pool.try_pop().expect("audio descriptor");
    assert!(!second.is_control());
    assert_eq!(second.block().frames(), 2);
    assert!(second.release());
}

/// A gate-closed episode longer than one descriptor can carry is split into
/// maximal markers, and the terminal token flushes the remainder first.
#[test]
fn long_silence_is_split_into_maximal_markers() {
    let (mut sender, mut receiver) = create_recording_transport();
    let RecordingReceiver { control, pool, .. } = &mut receiver;

    let total = MAX_SILENCE_FRAMES as usize + 4_465;
    assert!(sender.try_push_silence(total));

    let mut frames = 0usize;
    let mut markers = 0usize;
    while let Some(item) = pool.try_pop() {
        if item.is_silence() {
            let n = item.silence_frames();
            assert!(n > 0, "marker frame count must be positive");
            frames += n as usize;
            markers += 1;
        }
        assert!(item.release());
    }
    assert_eq!(frames, total, "the whole episode must be published");
    assert_eq!(markers, 2, "coalesced into maximal descriptors");

    assert!(sender.try_push_stream_stop());
    assert!(matches!(control.pop(), Ok(ControlPayload::StreamStop)));
}

/// Silence deferred behind a header that never confirms is real loss: it is
/// counted once at stream stop and never published to the previous segment.
#[test]
fn deferred_silence_without_confirmed_header_is_counted_as_loss_on_stop() {
    let _guard = crate::recording::buffer::overrun_count_lock();
    OVERRUN_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
    OVERRUN_FRAMES_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);

    let (mut sender, mut receiver) = create_recording_transport();
    let RecordingReceiver { control, pool, .. } = &mut receiver;

    assert!(sender.try_defer_silence(300, 44100));
    assert!(sender.try_push_stream_stop());
    assert_eq!(
        OVERRUN_FRAMES_COUNT.load(std::sync::atomic::Ordering::Relaxed),
        300
    );
    assert!(
        pool.try_pop().is_none(),
        "deferred silence must not be published"
    );
    assert!(matches!(control.pop(), Ok(ControlPayload::StreamStop)));

    OVERRUN_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
    OVERRUN_FRAMES_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// With a backlog of 200 markers and a consumer that frees credits while the
/// RT thread flushes, one call must still publish no more than the per-call
/// budget, and repeated calls must drain the whole backlog without losing frames.
#[test]
fn silence_flush_is_bounded_per_call_under_concurrent_release() {
    use crate::recording::pool::{MAX_SILENCE_FRAMES, MAX_SILENCE_MARKERS_PER_CALL};
    use std::sync::atomic::AtomicBool;

    let (mut sender, receiver) = create_recording_transport();
    let RecordingReceiver {
        control: _control,
        mut pool,
        ..
    } = receiver;
    let done = std::sync::Arc::new(AtomicBool::new(false));
    let done_c = std::sync::Arc::clone(&done);
    let consumer = std::thread::spawn(move || {
        let (mut markers, mut frames) = (0u64, 0u64);
        loop {
            match pool.try_pop() {
                Some(item) => {
                    if item.is_silence() {
                        markers += 1;
                        frames += u64::from(item.silence_frames());
                    }
                    assert!(item.release());
                }
                None => {
                    if done_c.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::yield_now();
                }
            }
        }
        (markers, frames)
    });

    let backlog_frames = 200 * u64::from(MAX_SILENCE_FRAMES);
    let mut pending = backlog_frames;
    let budget = u64::from(MAX_SILENCE_MARKERS_PER_CALL);
    while pending > 0 {
        let before = pending;
        let producer = sender.pool_producer_mut().unwrap();
        RecordingSender::flush_pending_silence(producer, &mut pending);
        let published = (before - pending) / u64::from(MAX_SILENCE_FRAMES);
        assert!(
            published <= budget,
            "one callback published {published} markers, budget is {budget}"
        );
        std::thread::yield_now();
    }

    done.store(true, Ordering::Release);
    let (markers, frames) = consumer.join().unwrap();
    assert_eq!(frames, backlog_frames, "no frame may be lost or duplicated");
    assert_eq!(markers, 200);
    assert!(sender.try_push_audio(&[1.0], &[2.0]));
}

/// Same-rate deferred silence is promoted behind the confirming barrier and
/// flushed ahead of the next audio block (no frame lost).
#[test]
fn deferred_silence_same_rate_is_promoted_behind_barrier() {
    let (mut sender, mut receiver) = create_recording_transport();
    let RecordingReceiver { control, pool, .. } = &mut receiver;

    assert!(sender.try_push_metadata(AudioMetadata {
        sample_rate: 44100.0,
        bit_depth: 32,
        channels: 2,
    }));
    assert!(matches!(control.pop(), Ok(ControlPayload::Metadata { .. })));
    let barrier = pool.try_pop().expect("initial barrier");
    assert!(barrier.is_barrier());
    assert!(barrier.release());

    // Defer 300 frames under the same 44.1 kHz timebase.
    assert!(sender.try_defer_silence(300, 44100));

    // The barrier retry confirms the same rate and promotes the batch.
    assert!(sender.try_push_metadata(AudioMetadata {
        sample_rate: 44100.0,
        bit_depth: 32,
        channels: 2,
    }));
    assert!(matches!(control.pop(), Ok(ControlPayload::Metadata { .. })));
    let barrier = pool.try_pop().expect("second barrier");
    assert!(barrier.is_barrier());
    assert!(barrier.release());

    // The next audio push flushes the silence before the audio descriptor.
    let left = [0.5f32];
    let right = [0.25f32];
    assert!(sender.try_push_audio(&left, &right));
    let silence = pool.try_pop().expect("silence must precede audio");
    assert!(silence.is_silence());
    assert_eq!(silence.silence_frames(), 300);
    assert!(silence.release());
    let audio = pool.try_pop().expect("audio after silence");
    assert!(!audio.is_silence() && !audio.is_barrier());
    assert!(audio.release());
}

/// Deferred silence captured at one rate must never be published into a
/// segment that confirms a different rate: it is accounted as loss instead.
#[test]
fn deferred_silence_across_rate_change_is_counted_as_loss() {
    use std::sync::atomic::Ordering;

    let _guard = crate::recording::buffer::overrun_count_lock();
    OVERRUN_COUNT.store(0, Ordering::Relaxed);
    OVERRUN_FRAMES_COUNT.store(0, Ordering::Relaxed);

    let (mut sender, mut receiver) = create_recording_transport();
    let RecordingReceiver { control, pool, .. } = &mut receiver;

    assert!(sender.try_push_metadata(AudioMetadata {
        sample_rate: 44100.0,
        bit_depth: 32,
        channels: 2,
    }));
    assert!(matches!(control.pop(), Ok(ControlPayload::Metadata { .. })));
    let barrier = pool.try_pop().expect("initial barrier");
    assert!(barrier.is_barrier());
    assert!(barrier.release());

    // The header is unconfirmed during a rate change: 300 frames were
    // observed at 44.1 kHz but the next confirmed barrier opens 48 kHz.
    assert!(sender.try_defer_silence(300, 44100));
    assert!(sender.try_push_metadata(AudioMetadata {
        sample_rate: 48000.0,
        bit_depth: 32,
        channels: 2,
    }));
    assert!(matches!(control.pop(), Ok(ControlPayload::Metadata { .. })));
    let barrier = pool.try_pop().expect("48 kHz barrier");
    assert!(barrier.is_barrier());
    assert!(barrier.release());

    // No silence descriptor may be emitted under the 48 kHz part.
    assert!(sender.try_push_audio(&[0.5], &[0.25]));
    let audio = pool.try_pop().expect("audio");
    assert!(
        !audio.is_silence(),
        "ambiguous silence must not be published"
    );
    assert!(audio.release());

    assert_eq!(
        OVERRUN_FRAMES_COUNT.load(Ordering::Relaxed),
        300,
        "ambiguous intentional silence must be reported as loss"
    );

    OVERRUN_COUNT.store(0, Ordering::Relaxed);
    OVERRUN_FRAMES_COUNT.store(0, Ordering::Relaxed);
}

/// A rate change while deferred frames exist discards only the old batch; new
/// frames at the new rate stay eligible for promotion.
#[test]
fn deferred_silence_rate_change_keeps_new_batch() {
    use std::sync::atomic::Ordering;

    let _guard = crate::recording::buffer::overrun_count_lock();
    OVERRUN_COUNT.store(0, Ordering::Relaxed);
    OVERRUN_FRAMES_COUNT.store(0, Ordering::Relaxed);

    let (mut sender, _receiver) = create_recording_transport();
    assert!(sender.try_defer_silence(200, 44100));
    assert!(sender.try_defer_silence(100, 48000));
    assert_eq!(OVERRUN_FRAMES_COUNT.load(Ordering::Relaxed), 200);

    // Promote the surviving 48 kHz batch: only the new-rate frames survive.
    assert!(sender.try_push_metadata(AudioMetadata {
        sample_rate: 48000.0,
        bit_depth: 32,
        channels: 2,
    }));
    assert_eq!(sender.deferred_silence_frames, 0);
    assert_eq!(
        sender.pending_silence_frames, 100,
        "the 48 kHz batch must be promoted behind the 48 kHz barrier"
    );

    OVERRUN_COUNT.store(0, Ordering::Relaxed);
    OVERRUN_FRAMES_COUNT.store(0, Ordering::Relaxed);
}

#[test]
fn t11_2_v23_try_push_audio_rejects_mismatched_and_oversized_channels() {
    let (mut sender, mut receiver) = create_recording_transport();
    assert!(!sender.try_push_audio(&[0.1, 0.2], &[0.1]));
    let oversized = vec![0.0f32; MAX_BLOCK_SIZE / 2 + 1];
    assert!(!sender.try_push_audio(&oversized, &oversized));
    assert!(
        receiver.pool_consumer_mut().work_is_empty(),
        "rejected geometry must not publish a partial/truncated block"
    );
}

#[test]
fn t11_2_v23_1_dropping_sender_accounts_unpublished_silence() {
    use std::sync::atomic::Ordering;

    let _guard = crate::recording::buffer::overrun_count_lock();
    OVERRUN_COUNT.store(0, Ordering::Relaxed);
    OVERRUN_FRAMES_COUNT.store(0, Ordering::Relaxed);

    let (mut sender, _receiver) = create_recording_transport();
    assert!(sender.try_push_metadata(AudioMetadata {
        sample_rate: 48000.0,
        bit_depth: 32,
        channels: 2,
    }));
    // Below MAX_SILENCE_FRAMES coalescing threshold so it stays pending on drop.
    assert!(sender.try_push_silence(77));
    drop(sender);

    assert_eq!(OVERRUN_COUNT.load(Ordering::Relaxed), 1);
    assert_eq!(OVERRUN_FRAMES_COUNT.load(Ordering::Relaxed), 77);

    OVERRUN_COUNT.store(0, Ordering::Relaxed);
    OVERRUN_FRAMES_COUNT.store(0, Ordering::Relaxed);
}
