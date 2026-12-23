// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use rtrb::{Consumer, Producer};

use super::super::buffer::{AlignedBlock, MAX_BLOCK_SIZE};
use super::{CONTROL_BARRIER_SLOT, Descriptor, PoolSlots, SILENCE_MARKER_SLOT};

/// I/O-thread half of the pool. `Send` by construction (single consumer).
pub struct PoolConsumer<const N: usize> {
    pub(super) inner: Arc<PoolSlots<N>>,
    pub(super) work: Consumer<Descriptor>,
    pub(super) free: Producer<u16>,
}

impl<const N: usize> PoolConsumer<N> {
    /// Number of descriptors waiting to be consumed.
    #[inline]
    pub fn work_available(&self) -> usize {
        self.work.slots()
    }

    /// `true` when the I/O thread has drained every published descriptor.
    #[inline]
    pub fn work_is_empty(&self) -> bool {
        self.work.is_empty()
    }

    /// `true` when the producer half has been dropped — the work ring can never
    /// receive another descriptor (used by the I/O loop's terminal condition).
    #[inline]
    pub fn work_is_abandoned(&self) -> bool {
        self.work.is_abandoned()
    }

    /// Pops the next descriptor and returns read access to its slot.
    ///
    /// Each popped item is one of three kinds, and the consumer must branch in this
    /// order: [`is_barrier`](InFlightBlock::is_barrier) (apply the pending control
    /// message), then [`is_silence`](InFlightBlock::is_silence) (write exactly
    /// [`silence_frames`](InFlightBlock::silence_frames) zero frames), and only then
    /// audio through [`block`](InFlightBlock::block). Control kinds carry no audio block;
    /// [`is_control`](InFlightBlock::is_control) is `true` for both, so it cannot decide
    /// what to write. Every popped item must be released exactly once. Popping a silence
    /// marker decrements the producer's in-flight silence-marker count.
    #[inline]
    pub fn try_pop(&mut self) -> Option<InFlightBlock<'_, N>> {
        let desc = self.work.pop().ok()?;
        if desc.slot == SILENCE_MARKER_SLOT {
            self.inner
                .silence_markers_in_flight
                .fetch_sub(1, Ordering::Relaxed);
        }
        if desc.slot == CONTROL_BARRIER_SLOT || desc.slot == SILENCE_MARKER_SLOT {
            // Neither control kind is associated with a pool slot.
            return Some(InFlightBlock {
                consumer: self,
                desc,
                block: None,
            });
        }
        // SAFETY: `desc` was popped from the `work` ring, whose SPSC producer
        // (RT thread) only publishes an in-bounds slot after finishing its
        // write. The bounds-checked array access yields the initialized slot's
        // non-null pointer. It cannot be re-acquired until release, so no other
        // thread touches this slot while we own it (state I/O-owned).
        let block = unsafe { &*self.inner.slots[desc.slot as usize].get() };
        Some(InFlightBlock {
            consumer: self,
            desc,
            block: Some(block),
        })
    }

    /// Total slots lost by dropping an `AcquiredSlot` without publishing.
    #[inline]
    pub fn leaked_slots(&self) -> u64 {
        self.inner.slot_leaks.load(Ordering::Relaxed)
    }
}

/// A pool slot owned by the I/O thread, mid-consume.
///
/// Consumed by [`release`](InFlightBlock::release). Dropping without releasing
/// leaks the slot and is counted in the producer's `leaked_slots()`.
#[must_use = "an in-flight pool block must be released; dropping it leaks the slot"]
pub struct InFlightBlock<'a, const N: usize> {
    consumer: &'a mut PoolConsumer<N>,
    desc: Descriptor,
    block: Option<&'a AlignedBlock<MAX_BLOCK_SIZE>>,
}

impl<const N: usize> InFlightBlock<'_, N> {
    /// `true` for a [control barrier](CONTROL_BARRIER_SLOT) — an ordering
    /// marker carrying no audio. The I/O thread must apply the pending control
    /// message (pushed to the control ring before the barrier) instead of
    /// writing a block.
    #[inline]
    pub fn is_barrier(&self) -> bool {
        self.desc.slot == CONTROL_BARRIER_SLOT
    }

    /// `true` for an [intentional-silence marker](SILENCE_MARKER_SLOT) — an
    /// ordering-correct marker carrying a suppressed-frame count and no audio
    /// block. The I/O thread must write that many zero frames (see
    /// [`silence_frames`](Self::silence_frames)); skipping it loses the duration.
    /// [`block`](Self::block) is unavailable for this kind.
    #[inline]
    pub fn is_silence(&self) -> bool {
        self.desc.slot == SILENCE_MARKER_SLOT
    }

    /// `true` when this descriptor references no pool slot (control barrier or
    /// silence marker).
    #[inline]
    pub fn is_control(&self) -> bool {
        self.is_barrier() || self.is_silence()
    }

    /// Suppressed stereo frame count carried by an
    /// [intentional-silence marker](SILENCE_MARKER_SLOT).
    ///
    /// # Panics
    ///
    /// Panics if this block is not a silence marker
    /// ([`is_silence`](Self::is_silence) is `false`).
    #[inline]
    pub fn silence_frames(&self) -> u16 {
        assert!(
            self.is_silence(),
            "a non-silence descriptor carries no suppressed frame count"
        );
        self.desc.valid_len
    }

    /// Sequence number carried by a control barrier descriptor.
    ///
    /// # Panics
    ///
    /// Panics if this block is not a barrier ([`is_barrier`](Self::is_barrier) is `false`).
    #[inline]
    pub fn barrier_seq(&self) -> u16 {
        assert!(
            self.is_barrier(),
            "an audio block does not carry a barrier sequence"
        );
        self.desc.valid_len
    }

    /// Read access to the audio block (consume it here; no copy out of the
    /// pool is needed).
    ///
    /// # Panics
    ///
    /// Panics on a [control barrier](CONTROL_BARRIER_SLOT) or a silence marker — neither
    /// carries an audio block; check [`is_control`](Self::is_control) first and handle
    /// [`is_barrier`](Self::is_barrier) and [`is_silence`](Self::is_silence) separately.
    #[inline]
    pub fn block(&self) -> &AlignedBlock<MAX_BLOCK_SIZE> {
        match self.block {
            Some(block) => block,
            None => panic!("a control/silence descriptor carries no audio block"),
        }
    }

    /// The descriptor that carried this block (slot index + valid length), or
    /// the barrier marker for [`control barriers`](CONTROL_BARRIER_SLOT).
    #[inline]
    pub fn descriptor(&self) -> Descriptor {
        self.desc
    }

    /// Returns the slot index to the free-list ring.
    ///
    /// For a control marker ([barrier](CONTROL_BARRIER_SLOT) or
    /// [silence](SILENCE_MARKER_SLOT)) this is a no-op that returns `true`: the marker holds
    /// no slot to recycle. For an audio block it returns `false` only if the free ring
    /// rejected the index; the slot is then dropped without release and counted by
    /// [`leaked_slots`](PoolConsumer::leaked_slots). Ring capacity makes that case
    /// unreachable under the pool's invariants, but the return value is not ignored by design.
    #[inline]
    pub fn release(self) -> bool {
        if self.is_control() {
            // No slot to recycle; ownership of the marker is simply dissolved.
            std::mem::forget(self);
            return true;
        }
        let pushed = self.consumer.free.push(self.desc.slot).is_ok();
        if pushed {
            // Ownership moved to the `free` ring; suppress the leak counter.
            std::mem::forget(self);
        }
        pushed
    }
}

impl<const N: usize> Drop for InFlightBlock<'_, N> {
    fn drop(&mut self) {
        self.consumer
            .inner
            .slot_leaks
            .fetch_add(1, Ordering::Relaxed);
    }
}
