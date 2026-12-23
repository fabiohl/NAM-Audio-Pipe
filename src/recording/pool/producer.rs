// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use rtrb::{Consumer, Producer};

use super::super::buffer::{AlignedBlock, MAX_BLOCK_SIZE};
use super::{
    CONTROL_BARRIER_SLOT, Descriptor, MAX_SILENCE_MARKERS_IN_FLIGHT, PoolSlots, SILENCE_MARKER_SLOT,
};

/// RT-thread half of the pool. `Send` by construction (single producer).
pub struct PoolProducer<const N: usize> {
    pub(super) inner: Arc<PoolSlots<N>>,
    pub(super) work: Producer<Descriptor>,
    pub(super) free: Consumer<u16>,
}

impl<const N: usize> PoolProducer<N> {
    /// Number of preallocated slots (== `N`).
    pub const fn capacity(&self) -> usize {
        N
    }

    /// Number of slots currently in the free ring (available to acquire).
    #[inline]
    pub fn free_available(&self) -> usize {
        self.free.slots()
    }

    /// Total slots lost by dropping an `AcquiredSlot` without publishing.
    #[inline]
    pub fn leaked_slots(&self) -> u64 {
        self.inner.slot_leaks.load(Ordering::Relaxed)
    }

    /// Pops a free slot index and returns exclusive mutable access to the
    /// preallocated block. `None` means the pool is exhausted — the caller
    /// accounts it as an overrun.
    #[inline]
    pub fn try_acquire(&mut self) -> Option<AcquiredSlot<'_, N>> {
        let idx = self.free.pop().ok()?;
        // SAFETY: `idx` was popped from the `free` ring, whose SPSC producer
        // (I/O thread) pushed it only after finishing reading the slot and
        // before any new descriptor for it was published. Therefore no other
        // thread can hold this slot while we own it (state RT-owned).
        let block = self.inner.slots[idx as usize].get();
        Some(AcquiredSlot {
            producer: self,
            idx,
            block,
        })
    }

    /// Drains the free ring for post-shutdown verification (acceptance: every
    /// index present exactly once — no ABA, no double-return).
    #[cfg(any(test, feature = "testing"))]
    pub fn drain_free_for_check(&mut self) -> Vec<u16> {
        let mut out = Vec::with_capacity(N);
        while let Ok(idx) = self.free.pop() {
            out.push(idx);
        }
        out
    }

    /// Publishes a **control barrier** carrying sequence number `seq` into the
    /// `work` ring.
    ///
    /// The barrier is a pure ordering marker: it tells the I/O thread that a
    /// control message — pushed into the dedicated control ring **just before**
    /// this call — must be applied at this exact position of the audio stream
    /// (mid-stream metadata changes). Unlike [`AcquiredSlot::publish`] it is
    /// *not* infallible by construction: it does not hold a pool slot, so the
    /// `work` ring may be full. Returns `false` on a full ring — the caller
    /// leaves the metadata unconfirmed and retries on the next callback (audio
    /// publication stays gated on the confirmation, so no ordering can break).
    #[inline]
    pub fn try_push_barrier(&mut self, seq: u16) -> bool {
        self.work
            .push(Descriptor {
                slot: CONTROL_BARRIER_SLOT,
                valid_len: seq,
            })
            .is_ok()
    }

    /// Publishes an **intentional-silence marker** carrying `frames` suppressed
    /// stereo frames into the `work` ring.
    ///
    /// The marker holds no pool slot: the I/O thread writes `frames` zero
    /// frames and dissolves the descriptor. Returns `false` on a full ring; the
    /// caller keeps the frame count pending and retries on the next callback,
    /// so the silence duration is never lost. `frames == 0` is rejected (a
    /// no-op marker would only add ring pressure).
    #[inline]
    pub fn try_push_silence(&mut self, frames: u16) -> bool {
        if frames == 0 {
            return true;
        }
        // Preserve the audio publish infallibility proof: markers may only
        // occupy the work-ring headroom reserved for them, never the
        // descriptors needed by audio (N - 1) and barriers (CONTROL_CAPACITY).
        if self.inner.silence_markers_in_flight.load(Ordering::Relaxed)
            >= MAX_SILENCE_MARKERS_IN_FLIGHT
        {
            return false;
        }
        // Reserve the credit *before* the descriptor becomes visible so the
        // I/O thread's decrement can never observe an unincremented count.
        self.inner
            .silence_markers_in_flight
            .fetch_add(1, Ordering::Relaxed);
        let pushed = self
            .work
            .push(Descriptor {
                slot: SILENCE_MARKER_SLOT,
                valid_len: frames,
            })
            .is_ok();
        if !pushed {
            self.inner
                .silence_markers_in_flight
                .fetch_sub(1, Ordering::Relaxed);
        }
        pushed
    }
}

/// A pool slot owned by the RT thread, mid-fill.
///
/// Consumed by [`publish`](AcquiredSlot::publish). Dropping without publishing
/// leaks the slot and is counted in `leaked_slots()`.
#[must_use = "an acquired pool slot must be published; dropping it leaks the slot"]
pub struct AcquiredSlot<'a, const N: usize> {
    producer: &'a mut PoolProducer<N>,
    idx: u16,
    block: *mut AlignedBlock<MAX_BLOCK_SIZE>,
}

impl<const N: usize> AcquiredSlot<'_, N> {
    /// The slot index this guard holds (test/bench verification aid).
    #[cfg(any(test, feature = "testing"))]
    pub fn slot_index(&self) -> u16 {
        self.idx
    }

    /// Mutable access to the preallocated audio block (write the frames here).
    #[inline]
    pub fn block_mut(&mut self) -> &mut AlignedBlock<MAX_BLOCK_SIZE> {
        // SAFETY: this slot is exclusively owned by the RT thread (popped from
        // `free`, not yet published), so forming `&mut` is sound and cannot
        // alias the I/O thread's reads.
        unsafe { &mut *self.block }
    }

    /// Publishes the slot to the I/O thread by pushing its descriptor.
    ///
    /// Infallible by construction: the `work` ring has capacity
    /// `N + CONTROL_CAPACITY + SILENCE_MARKER_RESERVE`, while at most `N - 1`
    /// audio descriptors, `CONTROL_CAPACITY` control barriers and
    /// `SILENCE_MARKER_RESERVE` silence markers can be pending in flight when
    /// this method is called (their sum is one less than the ring capacity).
    /// Returns `false` only on an invariant violation (a full `work` ring even
    /// with the marker reserve), in which case the slot is counted as leaked
    /// rather than double-returned. With the reserve enforced by
    /// [`MAX_SILENCE_MARKERS_IN_FLIGHT`], a legal configuration cannot reach
    /// this path.
    #[inline]
    pub fn publish(self) -> bool {
        // SAFETY: exclusive ownership (see `block_mut`).
        let raw_len = unsafe { (*self.block).valid_len() };
        debug_assert!(raw_len <= MAX_BLOCK_SIZE);
        // Checked 16-bit publication (no truncating `as u16`): `valid_len` is
        // structurally `<= MAX_BLOCK_SIZE`, and `MAX_BLOCK_SIZE < u16::MAX` is
        // a const invariant of `recording/buffer.rs`, so the conversion is
        // infallible for any legal block. A violation can only mean memory
        // corruption: fail closed instead of silently truncating the
        // descriptor word — `publish` reports `false`, the caller accounts an
        // overrun and the `Drop` counts the slot as leaked (the documented
        // invariant-violation contract of this method).
        let Ok(valid_len) = u16::try_from(raw_len) else {
            core::hint::cold_path();
            return false;
        };
        let desc = Descriptor {
            slot: self.idx,
            valid_len,
        };
        let pushed = self.producer.work.push(desc).is_ok();
        if pushed {
            // Ownership moved to the `work` ring; suppress the leak counter.
            std::mem::forget(self);
        }
        pushed
    }
}

impl<const N: usize> Drop for AcquiredSlot<'_, N> {
    fn drop(&mut self) {
        // A slot dropped mid-fill is gone forever (the free-ring producer is on
        // the I/O thread). Count it fail-closed toward overrun accounting.
        self.producer
            .inner
            .slot_leaks
            .fetch_add(1, Ordering::Relaxed);
    }
}
