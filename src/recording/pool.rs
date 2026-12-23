// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Preallocated pool + small-descriptor SPSC transport for the recording path.
//!
//! # Design
//!
//! This module provides a **preallocated slot pool** whose data never moves.
//! The RT thread pops a small slot *index* from a free-list ring, copies the
//! frames directly into the preallocated slot, and publishes a 4-byte
//! `Descriptor` through a second SPSC ring. The I/O thread pops the
//! descriptor, reads the block **in place**, and returns the index to the
//! free-list ring — the "return" channel. The 64 KiB payload is written once
//! and read once; only 4-byte descriptors and 2-byte indices travel through the
//! rings. Measured against the retired by-value ring, this removes an extra
//! L1/L2/LLC round-trip per quantum (~57% fewer data cache lines).
//!
//! ```text
//!            ┌──────────── free ring (u16 indices, I/O → RT) ────────────┐
//!            │                                                            │
//!   RT thread│  try_acquire() → pop index  │  publish() → push descriptor│
//!            ▼                                                           │
//!   ┌───────────────────────┐       ┌──────────────┐                     │
//!   │  pool.slots[idx]      │       │  work ring   │ (Descriptor, RT→IO) │
//!   │  (64 KiB, written     │◄──────┤  (4 bytes)   │                     │
//!   │   in place, never     │       └──────┬───────┘                     │
//!   │   moved)              │              │ try_pop()                   │
//!   └───────────────────────┘              ▼                             │
//!                                  I/O thread reads slot in place,        │
//!                                  then release() → push index ───────────┘
//! ```
//!
//! # Memory-traffic model
//!
//! Per quantum of `F` stereo frames (`B = 8·F` bytes, 64 B lines = `B/64`),
//! the producer writes the slot in place (`B`W) and the consumer reads the
//! slot plus writes its I/O buffer (`B`R + `B`W): **3·B/64** data lines,
//! compared with **7·B/64** for a by-value ring. This significantly reduces
//! CPU cache pressure and memory bandwidth consumption on the RT thread.
//!
//! # Ownership protocol & soundness
//!
//! Every slot index is in **exactly one** of four states at any instant, and
//! transitions are strictly ordered through the two SPSC rings:
//!
//! 1. **FREE** — the index sits in the `free` ring; the producer may pop it.
//! 2. **RT-owned** — the producer popped it; it fills the slot, then publishes.
//! 3. **IN-FLIGHT** — a `Descriptor{slot}` sits in the `work` ring.
//! 4. **I/O-owned** — the consumer popped the descriptor; it reads the slot,
//!    then releases (pushes the index back to `free`).
//!
//! Because `free` and `work` are strict SPSC FIFO channels and every slot
//! traverses `FREE → RT → IN-FLIGHT → I/O → FREE`, a slot can never be
//! returned twice (double-return) nor reused while still referenced by an older
//! descriptor (ABA): a slot index is observable by the producer again only
//! *after* the consumer released it, and each descriptor is consumed exactly
//! once in order. The unit tests prove this with a full ownership-transition
//! state machine plus an end-of-shutdown exactly-once drain.
//!
//! With `POOL_CAPACITY == 256` and the `work` ring sized to
//! `N + CONTROL_CAPACITY + SILENCE_MARKER_RESERVE`, the audio pushes are
//! infallible **by construction**:
//!
//! - **`publish`**: the producer holds ≥ 1 slot while filling, so at most `N - 1`
//!   audio descriptors can be in flight in `work`. Even with all `CONTROL_CAPACITY`
//!   metadata barriers and all `SILENCE_MARKER_RESERVE` silence markers pending,
//!   the ring contains at most
//!   `(N - 1) + CONTROL_CAPACITY + SILENCE_MARKER_RESERVE` descriptors, leaving
//!   at least 1 slot free in the equally-sized ring. Thus `publish` cannot fail
//!   structurally.
//! - **`release`**: the consumer holds ≥ 1 slot while reading, so `free` can
//!   hold at most `N - 1` indices when returning an audio slot. For barriers
//!   and silence markers, `release` does not push to `free`. Thus `release` can
//!   never fail structurally.
//!
//! [Silence markers](SILENCE_MARKER_SLOT) hold no slot, so they consume the one
//! spare descriptor the proof above leaves. [`MAX_SILENCE_MARKERS_IN_FLIGHT`]
//! caps them at exactly one: the producer admits one marker, and the I/O
//! consumer returns the credit when it pops it. A long gate-closed episode is
//! still coalesced (one marker per `MAX_SILENCE_FRAMES` frames) and a refused
//! marker stays pending for the next callback, so `publish` remains infallible
//! even with the work ring fully loaded and a stalled consumer.
//!
//! The only failure point is `try_acquire` on an empty `free` ring, which is
//! the pool's overrun condition — the caller accounts it as lost frames.
//!
//! A slot acquired (`AcquiredSlot`) or popped (`InFlightBlock`) but dropped
//! without `publish`/`release` is lost forever (the free-ring producer lives
//! on the opposite thread); `Drop` counts it in [`PoolProducer::leaked_slots`]
//! so such a bug degrades toward overrun accounting instead of corruption.

use std::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64};

use rtrb::{Consumer, Producer, RingBuffer};

use super::buffer::{AlignedBlock, CONTROL_CAPACITY, MAX_BLOCK_SIZE};

/// Number of preallocated slots (256 × ~64 KiB ≈ 16.8 MiB).
pub const POOL_CAPACITY: usize = 256;

/// Reserved slot index marking a **control barrier** in the `work` ring.
///
/// `0xFFFF` can never be handed out by [`PoolProducer::try_acquire`] (the free
/// ring is seeded with `0..N` and the compile-time invariant
/// `N < CONTROL_BARRIER_SLOT` of [`RecordingPool::new`] guarantees the seeded
/// domain can never emit the sentinel), so the value is free to act as
/// an ordering marker: the RT thread pushes it into the `work` ring right after
/// pushing a [`Metadata`](crate::recording::buffer::ControlPayload::Metadata)
/// into the dedicated control ring, telling the I/O thread that the control
/// message must be applied **at this exact position** of the audio stream.
///
/// # Why the barrier exists
///
/// The pool work ring and the control ring are independent SPSC FIFOs; polling
/// them in any fixed order cannot reconstruct the RT thread's publication order
/// when a rate change interleaves with audio (`... A4 A5 M B1 B2 ...`). The
/// barrier carries the ordering information *inside* the audio FIFO, so the
/// I/O thread applies `M` between `A5` and `B1`, keeping the transport
/// byte-exact under mid-stream metadata changes.
pub const CONTROL_BARRIER_SLOT: u16 = u16::MAX;

/// Reserved slot index marking an **intentional-silence marker** in the `work`
/// ring.
///
/// When the `Silence` noise gate suppresses a quantum, the RT thread publishes
/// this descriptor instead of a 64 KiB block of zeros: `valid_len` carries the
/// suppressed frame count (coalesced off-air-time), so the I/O thread can write
/// exactly that many zero frames. The marker holds no pool slot — its ownership
/// is dissolved on `release` — and it keeps the continuous-capture duration
/// invariant without copying zeros on the RT thread.
///
/// `u16::MAX - 1` can never be handed out by [`PoolProducer::try_acquire`] (the
/// free ring is seeded with `0..N` and [`RecordingPool::new`] const-asserts
/// `N < SILENCE_MARKER_SLOT`), so audio, control barriers and silence markers
/// stay distinguishable in the same FIFO.
pub const SILENCE_MARKER_SLOT: u16 = u16::MAX - 1;

/// Maximum frame count a single silence marker can carry (`valid_len` is a
/// `u16`). The RT thread coalesces longer gate-closed episodes into successive
/// markers of this size, so the `work` ring sees at most one marker per
/// `SILENCE_MARKER_SLOT` frames of silence.
pub const MAX_SILENCE_FRAMES: u16 = u16::MAX;

/// Maximum number of silence-marker descriptors allowed in flight at once.
///
/// The audio [`AcquiredSlot::publish`](AcquiredSlot::publish) infallibility
/// proof reserves `N - 1` descriptors for audio plus `CONTROL_CAPACITY` for
/// barriers and explicitly sizes the work ring with `SILENCE_MARKER_RESERVE`
/// extra descriptors for markers. Markers hold no pool slot, so the producer
/// caps them at that reserve; the I/O thread releases the credit when it pops
/// each marker.
pub const SILENCE_MARKER_RESERVE: usize = 16;

/// Maximum number of silence-marker descriptors allowed in flight at once.
///
/// Equal to [`SILENCE_MARKER_RESERVE`] so the work-ring headroom reserved for
/// markers can never be exceeded, which keeps audio `publish` structurally
/// infallible even with a lagging I/O consumer. A long gate-closed episode
/// coalesces into one marker per `MAX_SILENCE_FRAMES`; if more than the reserve
/// is pending, the remainder stays in the sender and is retried, never dropped.
pub const MAX_SILENCE_MARKERS_IN_FLIGHT: u32 = SILENCE_MARKER_RESERVE as u32;

/// Maximum markers one RT call may publish while draining a silence backlog.
///
/// The bound is structural rather than timing-dependent: the I/O consumer may
/// return credits while the callback is still flushing, so the flush loop must
/// carry its own budget. The remainder stays pending and is published on later
/// callbacks; callers that need the ordering (audio, metadata) are refused and
/// account the refusal, never reorder frames.
pub const MAX_SILENCE_MARKERS_PER_CALL: u32 = MAX_SILENCE_MARKERS_IN_FLIGHT;

/// Small descriptor published by the RT thread and consumed by the I/O thread.
///
/// `#[repr(C)]`, 4 bytes: the 16-bit slot index into the pool plus the valid
/// planar sample count. The payload itself stays in the preallocated slot —
/// only this word travels through the `work` SPSC ring. A descriptor with
/// [`slot == CONTROL_BARRIER_SLOT`](CONTROL_BARRIER_SLOT) is a control barrier;
/// one with [`slot == SILENCE_MARKER_SLOT`](SILENCE_MARKER_SLOT) is an
/// intentional-silence marker whose `valid_len` carries a frame count. Neither
/// control kind holds a pool slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Descriptor {
    /// Index of the pool slot holding the audio data,
    /// [`CONTROL_BARRIER_SLOT`] for a control barrier, or
    /// [`SILENCE_MARKER_SLOT`] for an intentional-silence marker.
    pub slot: u16,
    /// Valid f32 samples in the slot (`2 * frames`), as published by
    /// `fill_planar`. For a control barrier (`slot == CONTROL_BARRIER_SLOT`),
    /// this carries the sequence number `seq: u16` matching `ControlPayload::Metadata`;
    /// for a silence marker (`slot == SILENCE_MARKER_SLOT`) it carries the
    /// suppressed frame count.
    pub valid_len: u16,
}

/// The preallocated slot array shared between the RT and I/O threads.
///
/// `slots[i]` is accessed by a thread only while it owns index `i` according
/// to the ownership protocol above. `UnsafeCell` + `unsafe impl Sync` encode
/// "the *array* may be shared, but each *element* is exclusively owned at any
/// moment"; soundness rests on the ring-handoff protocol, not on locks.
struct PoolSlots<const N: usize> {
    slots: Box<[UnsafeCell<AlignedBlock<MAX_BLOCK_SIZE>>; N]>,
    /// Total slots acquired/popped but dropped without publish/release
    /// (fail-closed leak telemetry; see module docs).
    slot_leaks: AtomicU64,
    /// Silence-marker descriptors currently in flight in the `work` ring.
    /// Bounded by [`MAX_SILENCE_MARKERS_IN_FLIGHT`] to preserve the audio
    /// publish infallibility proof; the RT producer increments before pushing
    /// and the I/O consumer decrements when it pops the marker.
    silence_markers_in_flight: AtomicU32,
}

// SAFETY: `PoolSlots` may be shared between the two transport threads because
// access to any element is serialized by the ownership protocol: a mutable
// borrow of `slots[i]` exists only on the thread that popped index `i` from
// the `free` ring (RT thread) and ends before the `work` push; a shared borrow
// exists only on the thread that popped `Descriptor{i}` from the `work` ring
// (I/O thread) and ends before the `free` push. Both rings are SPSC, so at any
// instant at most one thread holds access to any given slot — no data race and
// no aliasing `&mut`. `slot_leaks` is a lock-free atomic.
unsafe impl<const N: usize> Sync for PoolSlots<N> {}

/// Full pool: two SPSC rings plus the preallocated slot array.
///
/// Created on the main thread at recording start and [`split`](Self::split)
/// into the two halves that move to the RT and I/O threads. Construction is
/// off-RT (cold path) and performs the single preallocation of the pool.
pub struct RecordingPool<const N: usize> {
    inner: Arc<PoolSlots<N>>,
    work: Producer<Descriptor>,
    work_consumer: Consumer<Descriptor>,
    free_consumer: Consumer<u16>,
    free: Producer<u16>,
}

impl<const N: usize> RecordingPool<N> {
    /// Preallocates `N` slots, dimensions the `work` ring to
    /// `N + CONTROL_CAPACITY + SILENCE_MARKER_RESERVE` to accommodate control
    /// barriers and silence markers without audio backpressure, and seeds the
    /// free-list ring with every index.
    ///
    /// # Panics
    ///
    /// Panics if `N == 0` (a pool with no slots is meaningless) or if the ring
    /// seeding fails — impossible for `N > 0` because `free` has capacity `N`,
    /// but checked explicitly so a wrong capacity can never silently reduce
    /// the pool.
    pub fn new() -> Self {
        // Compile-time invariant, checked for every instantiation: every
        // legal free-ring index `0..N` stays strictly below the reserved
        // `SILENCE_MARKER_SLOT` sentinel (and therefore below
        // `CONTROL_BARRIER_SLOT`). A future instantiation with
        // `N >= SILENCE_MARKER_SLOT` could seed a sentinel into the free ring,
        // where an audio slot could never be distinguished from a control
        // marker (silent ordering corruption); fail the build instead.
        const { assert!(N < SILENCE_MARKER_SLOT as usize) };
        assert!(N > 0, "RecordingPool requires at least one slot");
        let (work, work_consumer) = RingBuffer::new(N + CONTROL_CAPACITY + SILENCE_MARKER_RESERVE);
        let (mut free, free_consumer) = RingBuffer::new(N);
        // Seed the free ring with `0..N` using a `u16` counter: `N <
        // SILENCE_MARKER_SLOT` is const-asserted above, so the counter never
        // overflows and neither sentinel is ever seeded. This keeps
        // the checked, lossless semantics without a truncating `as u16` or a
        // fallible `try_from`/`expect` pair.
        let mut idx: u16 = 0;
        while (idx as usize) < N {
            free.push(idx)
                .unwrap_or_else(|_| panic!("free ring seeded with capacity {N}"));
            idx += 1;
        }
        let slots = {
            // SAFETY: `new_uninit` on an array of length N > 0 yields N
            // uninitialized slots; each is written exactly once below before
            // `assume_init`.
            let mut boxed = Box::<[UnsafeCell<AlignedBlock<MAX_BLOCK_SIZE>>; N]>::new_uninit();
            let ptr = boxed.as_mut_ptr() as *mut UnsafeCell<AlignedBlock<MAX_BLOCK_SIZE>>;
            for i in 0..N {
                // SAFETY: `i < N` and `ptr` addresses the `[_; N]` allocation, so
                // `ptr.add(i)` stays in bounds; each slot is written exactly once
                // before `assume_init`.
                unsafe {
                    ptr.add(i)
                        .write(UnsafeCell::new(AlignedBlock::<MAX_BLOCK_SIZE>::new_uninit()))
                };
            }
            // SAFETY: every slot was initialized in the loop above.
            unsafe { boxed.assume_init() }
        };
        Self {
            inner: Arc::new(PoolSlots {
                slots,
                slot_leaks: AtomicU64::new(0),
                silence_markers_in_flight: AtomicU32::new(0),
            }),
            work,
            work_consumer,
            free_consumer,
            free,
        }
    }

    /// Splits the pool into its two single-thread halves.
    ///
    /// `PoolProducer` moves to the RT thread; `PoolConsumer` moves to the I/O
    /// thread. Both halves share the preallocated slots through an `Arc` whose
    /// soundness is the ownership protocol documented at module level.
    pub fn split(self) -> (PoolProducer<N>, PoolConsumer<N>) {
        let producer = PoolProducer {
            inner: self.inner.clone(),
            work: self.work,
            free: self.free_consumer,
        };
        let consumer = PoolConsumer {
            inner: self.inner,
            work: self.work_consumer,
            free: self.free,
        };
        (producer, consumer)
    }
}

impl<const N: usize> Default for RecordingPool<N> {
    fn default() -> Self {
        Self::new()
    }
}

mod consumer;
mod producer;

pub use consumer::{InFlightBlock, PoolConsumer};
pub use producer::{AcquiredSlot, PoolProducer};

#[cfg(test)]
#[path = "pool_test.rs"]
mod pool_test;
