// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Recording transport.
//!
//! Recording audio travels through the **preallocated pool**
//! (`src/recording/pool.rs`): the RT thread `try_acquire`s a slot, fills it in
//! place and `publishes` a 4-byte `Descriptor`; the I/O thread pops the
//! descriptor, writes the 64 KiB block **in place** and `release`s the slot
//! back to the free ring. The pool only carries audio —
//! [`ControlPayload::Metadata`] and [`ControlPayload::StreamStop`] travel on a
//! small dedicated control ring (`CONTROL_CAPACITY` slots).
//!
//! # Ownership & lifecycle semantics
//!
//! [`RecordingSender`] (owned by [`crate::recording::guard::RecordingWorkerGuard`])
//! is the worker's **stop channel**: pushing
//! [`StreamStop`](ControlPayload::StreamStop) and then dropping the sender
//! (which drops both the control producer and the pool producer) arms the
//! worker's "abandoned **and** drained" terminal condition.

use rtrb::{Consumer, Producer};

use std::sync::atomic::Ordering;

use super::buffer::{
    AudioMetadata, ControlPayload, MAX_BLOCK_SIZE, OVERRUN_COUNT, OVERRUN_FRAMES_COUNT,
    RecordingLossCounters, create_control_ring_buffer,
};
use super::pool::{
    MAX_SILENCE_FRAMES, MAX_SILENCE_MARKERS_PER_CALL, POOL_CAPACITY, PoolConsumer, PoolProducer,
    RecordingPool,
};
use std::sync::Arc;

/// Producer half of the recording transport, held by
/// [`crate::recording::guard::RecordingWorkerGuard`] (RAII custody) and reached
/// by the RT callback through a raw pointer.
///
/// The RT thread is the sole writer of every channel it owns; the guard keeps
/// custody for the shutdown path.
pub struct RecordingSender {
    /// Control-ring producer (`None` when recording is disabled).
    control: Option<Producer<ControlPayload>>,
    /// Pool producer (`None` when recording is disabled).
    pool: Option<PoolProducer<POOL_CAPACITY>>,
    /// Local pending barrier waiting for pool work-ring capacity.
    /// Holds `(seq, meta)` if the metadata was pushed to the control ring
    /// but `try_push_barrier` failed on pool work ring backpressure.
    pending_barrier: Option<(u16, AudioMetadata)>,
    /// Monotonically increasing sequence number for metadata/barrier pairing.
    next_seq: u16,
    /// Frames intentionally suppressed by the `Silence` gate that have not yet
    /// been published as a silence marker. Accumulated on the RT thread
    /// (`O(1)`, no zero copies) and flushed as one descriptor per
    /// `MAX_SILENCE_FRAMES` frames at the next boundary (gate reopen, metadata
    /// change or stream stop).
    pending_silence_frames: u64,
    /// Intentional-silence frames observed while the header barrier is
    /// unconfirmed. Their segment is not yet known (the rate may be changing),
    /// so they are held here, never published ahead of the segment's own
    /// barrier, and promoted to `pending_silence_frames` once the barrier is
    /// confirmed. A stream stop before confirmation accounts them as loss.
    deferred_silence_frames: u64,
    /// Sample rate the deferred silence was captured at. Deferred frames may
    /// not be published under a barrier that confirms a different rate: doing
    /// so would attribute a segment to the wrong timebase and change its
    /// duration. `0` means no deferred batch is active.
    deferred_silence_rate: u32,
    /// Per-session loss counters shared with the receiver and worker guard.
    loss: Option<Arc<RecordingLossCounters>>,
}

/// Consumer half of the recording transport, moved to the `nam-recording-io`
/// worker thread.
pub struct RecordingReceiver {
    pub(crate) control: Consumer<ControlPayload>,
    pub(crate) pool: PoolConsumer<POOL_CAPACITY>,
    pub(crate) loss: Arc<RecordingLossCounters>,
}

impl RecordingSender {
    /// Publishes as many pending intentional-silence frames as the work ring
    /// accepts, leaving the remainder in `pending`. Returns `true` when every
    /// pending frame was published.
    ///
    /// Each descriptor carries at most [`MAX_SILENCE_FRAMES`] frames, so a long
    /// gate-closed episode is split into the minimum number of markers and a
    /// full ring never drops the count — it is retried on the next callback.
    /// At most [`MAX_SILENCE_MARKERS_PER_CALL`] markers are published per call,
    /// so the work per RT callback stays bounded even when the consumer frees
    /// credits concurrently.
    pub(crate) fn flush_pending_silence(
        pool: &mut PoolProducer<POOL_CAPACITY>,
        pending: &mut u64,
    ) -> bool {
        let mut budget = MAX_SILENCE_MARKERS_PER_CALL;
        while *pending > 0 {
            if budget == 0 {
                return false;
            }
            let chunk = (*pending).min(MAX_SILENCE_FRAMES as u64) as u16;
            if !pool.try_push_silence(chunk) {
                return false;
            }
            *pending -= chunk as u64;
            budget -= 1;
        }
        true
    }

    /// A fully-disabled sender (no channel present) — the dummy slot the RT
    /// callback dereferences unconditionally when recording is not enabled.
    pub const fn none() -> Self {
        Self {
            control: None,
            pool: None,
            pending_barrier: None,
            next_seq: 1,
            pending_silence_frames: 0,
            deferred_silence_frames: 0,
            deferred_silence_rate: 0,
            loss: None,
        }
    }

    /// Builds a sender from explicit channel halves. Test-only: production
    /// wiring always goes through [`create_recording_transport`].
    #[cfg(test)]
    pub(crate) fn from_parts(
        control: Option<Producer<ControlPayload>>,
        pool: Option<PoolProducer<POOL_CAPACITY>>,
    ) -> Self {
        Self {
            control,
            pool,
            pending_barrier: None,
            next_seq: 1,
            pending_silence_frames: 0,
            deferred_silence_frames: 0,
            deferred_silence_rate: 0,
            loss: Some(Arc::new(RecordingLossCounters::new())),
        }
    }

    /// Shared per-session loss counters (`None` when recording is disabled).
    #[must_use]
    pub fn loss_counters(&self) -> Option<Arc<RecordingLossCounters>> {
        self.loss.as_ref().map(Arc::clone)
    }

    /// RT-safe: credits one dropped recording block (`frames` stereo frames) to
    /// this session's counters and the cumulative process-wide telemetry.
    #[inline]
    pub fn record_overrun(&self, frames: u64) {
        if let Some(loss) = &self.loss {
            loss.record(1, frames);
        }
        OVERRUN_COUNT.fetch_add(1, Ordering::Relaxed);
        OVERRUN_FRAMES_COUNT.fetch_add(frames, Ordering::Relaxed);
    }

    /// Whether any producer channel is present (recording enabled).
    pub fn has_producer(&self) -> bool {
        self.control.is_some() || self.pool.is_some()
    }

    /// Mutable access to the control-ring producer.
    pub fn control_producer_mut(&mut self) -> Option<&mut Producer<ControlPayload>> {
        self.control.as_mut()
    }

    /// Mutable access to the pool producer.
    pub fn pool_producer_mut(&mut self) -> Option<&mut PoolProducer<POOL_CAPACITY>> {
        self.pool.as_mut()
    }

    /// Simultaneous split-borrow of both producer halves. Test-only: the RT
    /// path never needs both channels at once.
    #[cfg(test)]
    pub(crate) fn parts_mut(
        &mut self,
    ) -> (
        Option<&mut Producer<ControlPayload>>,
        Option<&mut PoolProducer<POOL_CAPACITY>>,
    ) {
        (self.control.as_mut(), self.pool.as_mut())
    }

    /// RT-safe: pushes one [`AudioMetadata`] payload through the control
    /// channel. Returns whether the payload was accepted (a full channel
    /// yields `false` — the caller retries or defers, never blocks).
    ///
    /// The metadata content travels on the control ring **and** a control
    /// barrier is pushed into the pool `work` ring so the I/O thread applies
    /// the header change at the exact stream position. The metadata is
    /// considered confirmed only when **both** pushes succeed — a failed
    /// barrier push leaves it unconfirmed and audio publication stays gated on
    /// the confirmation, so no ordering can break.
    #[inline]
    pub fn try_push_metadata(&mut self, meta: AudioMetadata) -> bool {
        let Some(control) = self.control.as_mut() else {
            return false;
        };
        let Some(pool) = self.pool.as_mut() else {
            return false;
        };

        // Silence accrued before the format change belongs to the previous
        // segment and rate: publish it before the metadata barrier opens the
        // new part. A rejected flush leaves the metadata unconfirmed (retried
        // next callback).
        if !Self::flush_pending_silence(pool, &mut self.pending_silence_frames) {
            return false;
        }

        // Single-slot local retry: if this identical metadata was already pushed
        // to control but its barrier failed due to work-ring backpressure, only
        // retry the barrier push instead of polluting control with duplicates.
        if let Some((p_seq, p_meta)) = self.pending_barrier
            && p_meta == meta
        {
            if pool.try_push_barrier(p_seq) {
                self.pending_barrier = None;
                self.promote_deferred_silence(p_meta.sample_rate);
                return true;
            }
            return false;
        }

        let seq = self.next_seq;
        if control
            .push(ControlPayload::Metadata { seq, meta })
            .is_err()
        {
            return false;
        }
        self.next_seq = self.next_seq.wrapping_add(1);

        if pool.try_push_barrier(seq) {
            self.pending_barrier = None;
            self.promote_deferred_silence(meta.sample_rate);
            true
        } else {
            self.pending_barrier = Some((seq, meta));
            false
        }
    }

    /// Counts deferred frames that cannot be attributed to the confirmed
    /// segment as loss, then clears the deferred batch.
    ///
    /// Deferred silence is only publishable when the barrier that opens the
    /// segment confirms the same sample rate it was captured at. A rate change
    /// while the header is unconfirmed makes the old batch's timebase
    /// ambiguous; writing it under the new rate would silently shorten or
    /// lengthen that part of the capture, so it is reported as loss instead.
    #[inline]
    fn discard_deferred_silence_as_loss(&mut self) {
        let frames = self.deferred_silence_frames;
        self.deferred_silence_frames = 0;
        self.deferred_silence_rate = 0;
        if frames > 0 {
            self.record_overrun(frames);
        }
    }

    /// Moves silence observed during the unconfirmed window behind the barrier
    /// that just opened its segment. Called only after the barrier is in the
    /// work ring; the pending counter is already empty, so the next flush
    /// publishes these frames after the barrier and before any audio.
    ///
    /// `confirmed_rate` is the rate the barrier just confirmed. Frames deferred
    /// under a different rate are ambiguous and accounted as loss rather than
    /// published into the wrong segment.
    #[inline]
    fn promote_deferred_silence(&mut self, confirmed_rate: f32) {
        if self.deferred_silence_frames == 0 {
            return;
        }
        if self.deferred_silence_rate == confirmed_rate as u32 {
            self.pending_silence_frames = self
                .pending_silence_frames
                .saturating_add(self.deferred_silence_frames);
            self.deferred_silence_frames = 0;
            self.deferred_silence_rate = 0;
        } else {
            self.discard_deferred_silence_as_loss();
        }
    }

    /// RT-safe: holds `frames` intentionally suppressed frames observed at
    /// `sample_rate` while the header barrier is unconfirmed (see
    /// `deferred_silence_frames`). Only the accumulator is touched; nothing is
    /// published before the barrier.
    ///
    /// Returns whether the transport is able to keep the count (a missing
    /// channel yields `false`).
    #[inline]
    pub fn try_defer_silence(&mut self, frames: usize, sample_rate: u32) -> bool {
        if frames == 0 {
            return true;
        }
        if self.control.is_none() || self.pool.is_none() {
            return false;
        }
        if self.deferred_silence_frames > 0 && self.deferred_silence_rate != sample_rate {
            // A rate change while unconfirmed: the previous batch belongs to a
            // segment that can no longer be opened under its own timebase.
            self.discard_deferred_silence_as_loss();
        }
        self.deferred_silence_rate = sample_rate;
        self.deferred_silence_frames = self.deferred_silence_frames.saturating_add(frames as u64);
        true
    }

    /// RT-safe: publishes one stereo audio block into the pool —
    /// `try_acquire` → `fill_planar` in place → `publish`. Zero heap
    /// allocations on the RT thread. Returns whether the block was accepted
    /// (`false` = mismatched/oversized channel geometry, pool exhausted, or no
    /// channel — the caller accounts it as an overrun).
    #[inline]
    pub fn try_push_audio(&mut self, left: &[f32], right: &[f32]) -> bool {
        if left.len() != right.len() || left.len() > MAX_BLOCK_SIZE / 2 {
            return false;
        }
        let Some(producer) = self.pool.as_mut() else {
            return false;
        };
        // Ordering: intentional silence that preceded this audio block must
        // reach the I/O thread first. A rejected flush means the work ring is
        // saturated — the audio publish would fail too, so the caller's
        // overrun accounting stays truthful.
        if !Self::flush_pending_silence(producer, &mut self.pending_silence_frames) {
            return false;
        }
        let Some(mut slot) = producer.try_acquire() else {
            return false;
        };
        slot.block_mut().fill_planar(left, right);
        slot.publish()
    }

    /// RT-safe: records `frames` stereo frames intentionally suppressed by the
    /// `Silence` noise gate. The sender accumulates the count and publishes at
    /// most one zero-copy descriptor per [`MAX_SILENCE_FRAMES`] frames — the RT
    /// thread never copies zeros or allocates.
    ///
    /// Returns whether the transport is able to keep the count (a missing
    /// channel yields `false`; a temporarily full work ring keeps the frames
    /// pending in the sender and still returns `true`).
    #[inline]
    pub fn try_push_silence(&mut self, frames: usize) -> bool {
        if frames == 0 {
            return true;
        }
        let Some(pool) = self.pool.as_mut() else {
            return false;
        };
        if self.control.is_none() {
            return false;
        }
        self.pending_silence_frames = self.pending_silence_frames.saturating_add(frames as u64);
        if self.pending_silence_frames >= MAX_SILENCE_FRAMES as u64 {
            Self::flush_pending_silence(pool, &mut self.pending_silence_frames);
        }
        true
    }

    /// RT-safe: pushes the terminal [`StreamStop`](ControlPayload::StreamStop)
    /// token. Returns whether it was accepted.
    #[inline]
    pub fn try_push_stream_stop(&mut self) -> bool {
        let Some(control) = self.control.as_mut() else {
            return false;
        };
        // Drain the last pending silence before the terminal token so the WAV
        // duration covers every gate-closed frame.
        if let Some(pool) = self.pool.as_mut()
            && !Self::flush_pending_silence(pool, &mut self.pending_silence_frames)
        {
            return false;
        }
        if control.push(ControlPayload::StreamStop).is_err() {
            return false;
        }
        self.account_unpublished_silence();
        true
    }

    /// Accounts intentional silence the sender still holds and never published
    /// as loss, then clears it. Called after the stop token is delivered (only
    /// the deferred share can remain then, since the pending share was flushed
    /// ahead of the token) and at teardown when the token could not be
    /// delivered in time. Frames that never reach the pool must not disappear
    /// silently, and they must not be written to a segment they do not belong to.
    pub(crate) fn account_unpublished_silence(&mut self) {
        let frames = self
            .pending_silence_frames
            .saturating_add(self.deferred_silence_frames);
        self.pending_silence_frames = 0;
        self.deferred_silence_frames = 0;
        if frames > 0 {
            self.record_overrun(frames);
        }
    }

    /// Total slots lost by dropping an `AcquiredSlot` without publishing.
    pub fn leaked_slots(&self) -> u64 {
        self.pool.as_ref().map_or(0, |p| p.leaked_slots())
    }
}

impl Drop for RecordingSender {
    fn drop(&mut self) {
        // Ensure any pending or deferred intentional silence that was never
        // flushed via `try_push_stream_stop` is accounted in overrun telemetry
        // rather than silently disappearing when the sender is abandoned.
        self.account_unpublished_silence();
    }
}

impl Default for RecordingSender {
    fn default() -> Self {
        Self::none()
    }
}

impl RecordingReceiver {
    /// `true` when every producer side is gone and every channel is fully
    /// drained — the worker's terminal condition (2).
    pub fn is_fully_drained(&self) -> bool {
        self.control.is_abandoned()
            && self.control.is_empty()
            && self.pool.work_is_abandoned()
            && self.pool.work_is_empty()
    }

    /// Mutable access to the pool consumer (audio descriptors + slot
    /// recycling).
    pub fn pool_consumer_mut(&mut self) -> &mut PoolConsumer<POOL_CAPACITY> {
        &mut self.pool
    }

    /// Mutable access to the control-ring consumer.
    #[cfg(any(test, feature = "testing"))]
    pub fn control_consumer_mut(&mut self) -> &mut Consumer<ControlPayload> {
        &mut self.control
    }

    /// Total slots lost by dropping an `AcquiredSlot` without publishing.
    pub fn leaked_slots(&self) -> u64 {
        self.pool.leaked_slots()
    }

    /// Shared per-session loss counters for this recording worker.
    #[must_use]
    pub fn loss_counters(&self) -> Arc<RecordingLossCounters> {
        Arc::clone(&self.loss)
    }
}

/// Builds a fresh recording transport pair (sender → RT / guard, receiver →
/// worker).
///
/// The pool preallocates `POOL_CAPACITY` × ~64 KiB slots (≈ 16.8 MiB); the
/// control ring adds a negligible 4 × 128 B.
pub fn create_recording_transport() -> (RecordingSender, RecordingReceiver) {
    let (control, control_consumer) = create_control_ring_buffer(super::buffer::CONTROL_CAPACITY);
    let pool = RecordingPool::<POOL_CAPACITY>::new();
    let (pool_producer, pool_consumer) = pool.split();
    let loss = Arc::new(RecordingLossCounters::new());
    let sender = RecordingSender {
        control: Some(control),
        pool: Some(pool_producer),
        pending_barrier: None,
        next_seq: 1,
        pending_silence_frames: 0,
        deferred_silence_frames: 0,
        deferred_silence_rate: 0,
        loss: Some(Arc::clone(&loss)),
    };
    let receiver = RecordingReceiver {
        control: control_consumer,
        pool: pool_consumer,
        loss,
    };
    (sender, receiver)
}

#[cfg(test)]
#[path = "transport_test.rs"]
mod transport_test;
