// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! RT-safe trigger slot for causal dual-stream ordering (`capture -> playback`).
//!
//! When the playback stream is connected with `StreamFlags::TRIGGER`, PipeWire
//! does not schedule its `process` callback until `pw_stream_trigger_process`
//! is called explicitly. [`PlaybackTriggerSlot`] lets the capture RT callback
//! trigger playback immediately after publishing the DSP block to `DspBridge`,
//! while keeping stream ownership inside `AppState` on the control thread.

use pipewire as pw;
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};

/// Outcome of a single [`PlaybackTriggerSlot::trigger`] call on the RT thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerResult {
    /// Slot is currently disarmed (startup/teardown window); no FFI call made.
    Disarmed,
    /// `pw_stream_trigger_process` succeeded (`rc >= 0`).
    Triggered,
    /// `pw_stream_trigger_process` returned a negative errno code.
    Failed(i32),
}

/// Lock-free atomic pointer slot holding the active playback `pw_stream` handle.
///
/// Armed by the control thread after `AppState` is constructed (before
/// `thread_loop.start()`) and disarmed after `thread_loop.stop()` (before
/// `drop(app_state)`), so the RT capture callback never dereferences a freed
/// stream across reconnect cycles. [`ArmedTrigger`] enforces that order.
pub struct PlaybackTriggerSlot {
    stream_ptr: AtomicPtr<pw::sys::pw_stream>,
}

impl Default for PlaybackTriggerSlot {
    fn default() -> Self {
        Self::new()
    }
}

/// Thread-loop lifecycle operations driven by [`ArmedTrigger`].
pub trait LoopControl {
    /// Starts the loop thread.
    fn start_loop(&self);
    /// Stops the loop thread and waits until it has exited. The loop lock must not be held.
    fn halt_loop(&self);
}

impl LoopControl for pw::thread_loop::ThreadLoopBox {
    fn start_loop(&self) {
        self.start();
    }

    fn halt_loop(&self) {
        self.stop();
    }
}

/// Armed window of a [`PlaybackTriggerSlot`], bound to the thread loop that drives its streams.
///
/// Dropping the guard halts the loop when it was started and only then disarms
/// the slot. The order `stop -> disarm` therefore holds on normal exit and on
/// unwind. Declare the guard after the playback stream owner and after the loop,
/// so that it is dropped before the stream is released.
pub struct ArmedTrigger<'a, L: LoopControl> {
    slot: &'a PlaybackTriggerSlot,
    loop_: &'a L,
    loop_started: bool,
}

impl<L: LoopControl> ArmedTrigger<'_, L> {
    /// Starts the bound loop. The slot stays armed across the start.
    pub fn start_loop(&mut self) {
        self.loop_.start_loop();
        self.loop_started = true;
    }
}

impl<L: LoopControl> Drop for ArmedTrigger<'_, L> {
    fn drop(&mut self) {
        if self.loop_started {
            self.loop_.halt_loop();
        }
        self.slot.disarm();
    }
}

impl PlaybackTriggerSlot {
    /// Creates a new disarmed trigger slot.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            stream_ptr: AtomicPtr::new(ptr::null_mut()),
        }
    }

    /// Arms the slot with the raw `pw_stream` handle of the active playback stream.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that:
    /// 1. `stream` is valid and its underlying C `pw_stream` allocation remains
    ///    live and unmoved for the entire armed window (between `thread_loop.start()`
    ///    and `thread_loop.stop()`).
    /// 2. [`Self::disarm`] is called after `thread_loop.stop()` — when no RT
    ///    callback can execute — and strictly before `drop(app_state)` destroys
    ///    the `pw_stream`.
    pub unsafe fn arm(&self, stream: &pw::stream::Stream) {
        self.stream_ptr
            .store(stream.as_raw_ptr(), Ordering::Release);
    }

    /// Arms the slot and returns the guard that halts `loop_` and disarms the slot on drop.
    ///
    /// # Safety
    ///
    /// Same contract as [`Self::arm`]. The returned guard must be dropped before
    /// the owner of `stream` is released, which the declaration order of the
    /// caller must guarantee on normal exit and on unwind.
    pub unsafe fn arm_until<'a, L: LoopControl>(
        &'a self,
        stream: &pw::stream::Stream,
        loop_: &'a L,
    ) -> ArmedTrigger<'a, L> {
        // SAFETY: the caller upholds the `arm` contract, and the guard returned
        // below disarms the slot before the caller may release `stream`.
        unsafe { self.arm(stream) };
        ArmedTrigger {
            slot: self,
            loop_,
            loop_started: false,
        }
    }

    /// Disarms the slot so subsequent [`Self::trigger`] calls become no-ops.
    ///
    /// Must be called after `thread_loop.stop()` and before `drop(app_state)`.
    pub fn disarm(&self) {
        self.stream_ptr.store(ptr::null_mut(), Ordering::Release);
    }

    /// Triggers playback processing for the current PipeWire quantum.
    ///
    /// RT-safe: performs one `Acquire` load and, when armed, one non-blocking
    /// `pw_stream_trigger_process` call with zero allocation, zero lock, and
    /// zero logging.
    #[inline]
    pub fn trigger(&self) -> TriggerResult {
        self.trigger_with(|ptr| {
            // SAFETY: `arm` guarantees `ptr` points to a valid C `pw_stream` owned
            // by `AppState` for the entire active loop window, and `disarm` clears
            // it after `thread_loop.stop()` before `drop(app_state)`. PipeWire
            // documents `pw_stream_trigger_process` as RT-safe when driving a
            // `PW_STREAM_FLAG_TRIGGER` stream within the same loop.
            unsafe { pw::sys::pw_stream_trigger_process(ptr) }
        })
    }

    #[inline]
    fn trigger_with(&self, process: impl FnOnce(*mut pw::sys::pw_stream) -> i32) -> TriggerResult {
        let ptr = self.stream_ptr.load(Ordering::Acquire);
        if ptr.is_null() {
            return TriggerResult::Disarmed;
        }
        let rc = process(ptr);
        if rc >= 0 {
            TriggerResult::Triggered
        } else {
            TriggerResult::Failed(rc)
        }
    }

    #[cfg(test)]
    fn arm_raw(&self, stream: *mut pw::sys::pw_stream) {
        self.stream_ptr.store(stream, Ordering::Release);
    }

    #[cfg(test)]
    fn is_armed(&self) -> bool {
        !self.stream_ptr.load(Ordering::Acquire).is_null()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    fn fake_stream() -> *mut pw::sys::pw_stream {
        ptr::NonNull::<pw::sys::pw_stream>::dangling().as_ptr()
    }

    struct RecordingLoop<'a> {
        slot: &'a PlaybackTriggerSlot,
        log: &'a RefCell<Vec<String>>,
    }

    impl LoopControl for RecordingLoop<'_> {
        fn start_loop(&self) {
            self.log.borrow_mut().push("start".to_owned());
        }

        fn halt_loop(&self) {
            self.log
                .borrow_mut()
                .push(format!("halt:armed={}", self.slot.is_armed()));
        }
    }

    struct StreamWitness<'a> {
        slot: &'a PlaybackTriggerSlot,
        log: &'a RefCell<Vec<String>>,
    }

    impl Drop for StreamWitness<'_> {
        fn drop(&mut self) {
            self.log
                .borrow_mut()
                .push(format!("stream_drop:armed={}", self.slot.is_armed()));
        }
    }

    #[test]
    fn new_slot_starts_disarmed_without_panic() {
        let slot = PlaybackTriggerSlot::new();
        assert_eq!(slot.trigger(), TriggerResult::Disarmed);
    }

    #[test]
    fn disarm_keeps_slot_disarmed_and_idempotent() {
        let slot = PlaybackTriggerSlot::default();
        slot.disarm();
        assert_eq!(slot.trigger(), TriggerResult::Disarmed);
        slot.disarm();
        assert_eq!(slot.trigger(), TriggerResult::Disarmed);
    }

    #[test]
    fn armed_slot_forwards_pointer_and_maps_return_code() {
        let slot = PlaybackTriggerSlot::new();
        let stream = fake_stream();
        slot.arm_raw(stream);
        let mut seen = None;
        let ok = slot.trigger_with(|p| {
            seen = Some(p);
            0
        });
        assert_eq!(ok, TriggerResult::Triggered);
        assert_eq!(seen, Some(stream));
        assert_eq!(slot.trigger_with(|_| -5), TriggerResult::Failed(-5));
    }

    #[test]
    fn disarmed_slot_never_calls_process() {
        let slot = PlaybackTriggerSlot::new();
        slot.arm_raw(fake_stream());
        slot.disarm();
        let calls = Cell::new(0_u32);
        let result = slot.trigger_with(|_| {
            calls.set(calls.get() + 1);
            0
        });
        assert_eq!(result, TriggerResult::Disarmed);
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn guard_halts_loop_before_disarm_and_before_stream_drop() {
        let slot = PlaybackTriggerSlot::new();
        let log = RefCell::new(Vec::new());
        slot.arm_raw(fake_stream());
        let loop_ = RecordingLoop {
            slot: &slot,
            log: &log,
        };
        let stream = StreamWitness {
            slot: &slot,
            log: &log,
        };
        let mut guard = ArmedTrigger {
            slot: &slot,
            loop_: &loop_,
            loop_started: false,
        };
        guard.start_loop();
        drop(guard);
        drop(stream);
        assert_eq!(
            *log.borrow(),
            ["start", "halt:armed=true", "stream_drop:armed=false"]
        );
        assert!(!slot.is_armed());
    }

    #[test]
    fn guard_keeps_order_when_unwinding_after_arm() {
        let slot = PlaybackTriggerSlot::new();
        let log = RefCell::new(Vec::new());
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let loop_ = RecordingLoop {
                slot: &slot,
                log: &log,
            };
            let _stream = StreamWitness {
                slot: &slot,
                log: &log,
            };
            slot.arm_raw(fake_stream());
            let mut guard = ArmedTrigger {
                slot: &slot,
                loop_: &loop_,
                loop_started: false,
            };
            guard.start_loop();
            panic!("simulated failure inside the armed window");
        }));
        assert!(outcome.is_err());
        assert_eq!(
            *log.borrow(),
            ["start", "halt:armed=true", "stream_drop:armed=false"]
        );
        assert!(!slot.is_armed());
    }

    #[test]
    fn guard_disarms_without_halting_when_loop_never_started() {
        let slot = PlaybackTriggerSlot::new();
        let log = RefCell::new(Vec::new());
        slot.arm_raw(fake_stream());
        let loop_ = RecordingLoop {
            slot: &slot,
            log: &log,
        };
        let stream = StreamWitness {
            slot: &slot,
            log: &log,
        };
        let guard = ArmedTrigger {
            slot: &slot,
            loop_: &loop_,
            loop_started: false,
        };
        drop(guard);
        drop(stream);
        assert_eq!(*log.borrow(), ["stream_drop:armed=false"]);
        assert!(!slot.is_armed());
    }
}
