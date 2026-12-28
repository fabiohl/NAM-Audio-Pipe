// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Thread marking of the PipeWire RT data-loop thread, consultable at O(1).
//!
//! The PipeWire log handler (`pw_host::log_redirect`) intercepts SPA log
//! events raised by PipeWire internals. Those events can fire on the RT data
//! thread, and dispatching them through `log::*` there would drag blocking
//! locks and horizon allocations into the audio callback. The
//! handler therefore needs a cheap, lock-free answer to "am I running on the
//! RT callback thread?".
//!
//! That answer is thread-local state: each thread owns its own mark, and the
//! consumer-owned hook on the data thread is the first `process()` quantum,
//! where `thread::configure_realtime_thread_with` applies the real-time setup
//! (DAZ/FTZ, affinity, scheduler promotion) and arms the mark right after the
//! scheduler step. Arming is deliberately tied to that hook regardless of the
//! promotion outcome: the honest-policy semantics record FIFO, RR or even a
//! fallback `SCHED_OTHER` without changing *which* thread runs the callback —
//! and it is exactly that thread whose log events must be offloaded.
//!
//! The mark dies with its thread: when the bounded-reconnect cycle stops one
//! `pw_thread_loop` (joining its data thread) and the next instance spawns a
//! fresh one, the new data thread starts unmarked and re-arms in its own
//! first quantum.
//!
//! Two RT roles exist. The **capture** role is the thread that runs the first
//! `process()` quantum of the capture stream (`rt_mark_current_thread`). The
//! **playback** role is granted to a thread that runs the playback callback
//! on a different thread than capture (`rt_mark_playback_thread`); it is
//! exclusive across threads, so at most one playback thread holds the
//! playback producer at a time. The claim is released off-RT during host
//! teardown via [`rt_release_playback_claim`] after `ThreadLoop::stop()`
//! joins the data threads — avoiding any TLS `Drop` destructor (and
//! `__cxa_thread_atexit` allocation) on the RT playback thread. Each role
//! owns its own off-RT log ring, so every SPSC producer keeps a single writer.
//!
//! # Consultation contract
//!
//! `rt_is_current_thread_marked` is one TLS load plus a branch: no lock, no
//! allocation, no syscall — valid on the RT thread at any time. The TLS cell
//! is const-initialized (`Cell<bool>` has no `Drop`), so access compiles to a
//! direct thread-storage read without lazy-init machinery.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

/// Process-wide owner ID holding the playback role (`0` = unclaimed).
static PLAYBACK_OWNER: AtomicU64 = AtomicU64::new(0);
/// Monotonic generator for non-zero playback role owner IDs.
static NEXT_PLAYBACK_OWNER_ID: AtomicU64 = AtomicU64::new(1);

/// Allocates a unique non-zero owner ID for a host instance's playback claim.
#[inline]
pub fn next_playback_owner_id() -> u64 {
    loop {
        let id = NEXT_PLAYBACK_OWNER_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

thread_local! {
    /// Per-thread mark: `true` on any RT data thread (capture or playback).
    /// Const-initialized so access needs no lazy-init check.
    static RT_MARK: Cell<bool> = const { Cell::new(false) };
    /// Per-thread role: `true` only on the playback RT thread.
    static PLAYBACK_ROLE: Cell<bool> = const { Cell::new(false) };
}

/// Marks the calling thread as the RT callback thread. Idempotent.
///
/// Returns the new mark state of the thread (always `true`). Arming a thread
/// that was already marked re-asserts the mark instead of signalling an
/// error: the configuration hook runs only once per data thread in
/// production, and test-harness reuse of the same thread re-arms harmlessly.
#[inline]
pub fn rt_mark_current_thread() -> bool {
    RT_MARK.with(|mark| mark.set(true));
    true
}

/// Grants the playback RT role to the calling thread for `owner_id`.
///
/// Returns `true` when the calling thread holds the playback role afterwards.
/// Returns `false` when `owner_id == 0`, when another live owner already holds
/// the role, or when the calling thread is the capture-marked RT thread (a
/// thread holds one role). A refused thread stays unmarked and keeps the
/// synchronous log path.
pub fn rt_mark_playback_thread(owner_id: u64) -> bool {
    if owner_id == 0 {
        return false;
    }
    if PLAYBACK_ROLE.with(Cell::get) {
        return true;
    }
    if RT_MARK.with(Cell::get) {
        return false;
    }
    if PLAYBACK_OWNER
        .compare_exchange(0, owner_id, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    PLAYBACK_ROLE.with(|role| role.set(true));
    RT_MARK.with(|mark| mark.set(true));
    true
}

/// Releases the process-wide playback claim off-RT if still held by `owner_id`.
///
/// Called during host teardown after `ThreadLoop::stop()` has joined all
/// PipeWire data threads so a subsequent reconnect cycle can claim the role
/// without registering a TLS destructor (`__cxa_thread_atexit`) on the RT
/// playback thread. A rejected instance passing its own `owner_id` can never
/// clear the active owner's claim.
pub fn rt_release_playback_claim(owner_id: u64) {
    if owner_id == 0 {
        return;
    }
    let _ = PLAYBACK_OWNER.compare_exchange(owner_id, 0, Ordering::Release, Ordering::Relaxed);
}

/// Clears the calling thread's RT mark. Idempotent.
///
/// Returns the new mark state (`false`). Production never needs this — the
/// mark dies together with the data thread — but tests and defensive
/// teardown paths use it to leave no residue on shared threads.
#[cfg(test)]
#[inline]
pub fn rt_unmark_current_thread() -> bool {
    RT_MARK.with(|mark| mark.set(false));
    if PLAYBACK_ROLE.with(|role| role.replace(false)) {
        PLAYBACK_OWNER.store(0, Ordering::Release);
    }
    false
}

/// O(1) consultation used by the PipeWire log handler.
///
/// `true` only on a thread previously marked by [`rt_mark_current_thread`].
/// Guaranteed free of locks, allocations and syscalls, so it can be evaluated
/// for every intercepted log event on the RT thread.
#[inline]
pub fn rt_is_current_thread_playback() -> bool {
    PLAYBACK_ROLE.with(Cell::get)
}

/// `true` only on the capture-marked RT thread (not on the playback role).
#[inline]
pub fn rt_is_current_thread_capture() -> bool {
    RT_MARK.with(Cell::get) && !PLAYBACK_ROLE.with(Cell::get)
}

/// `true` on any thread holding an RT log role (capture or playback).
#[inline]
pub fn rt_is_current_thread_marked() -> bool {
    RT_MARK.with(Cell::get)
}

/// Serializes tests that claim the process-wide playback role or depend on it.
#[cfg(test)]
pub(crate) static PLAYBACK_CLAIM_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// RAII guard that releases the process-wide playback claim for `owner_id` on drop.
///
/// Must be constructed off-RT before starting `ThreadLoop` and dropped only
/// after `ThreadLoop::stop()` / `drop(thread_loop)` has joined all RT threads.
pub struct PlaybackClaimGuard {
    owner_id: u64,
}

impl PlaybackClaimGuard {
    /// Allocates a fresh non-zero owner ID and arms the off-RT release guard.
    #[inline]
    pub fn new() -> Self {
        Self {
            owner_id: next_playback_owner_id(),
        }
    }

    /// Returns the unique owner ID bound to this guard.
    #[inline]
    pub fn owner_id(&self) -> u64 {
        self.owner_id
    }
}

impl Default for PlaybackClaimGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PlaybackClaimGuard {
    fn drop(&mut self) {
        rt_release_playback_claim(self.owner_id);
    }
}

/// RAII test guard that releases the process-wide playback claim on drop.
#[cfg(test)]
pub(crate) struct PlaybackClaimReleaseGuard(pub(crate) u64);

#[cfg(test)]
impl Drop for PlaybackClaimReleaseGuard {
    fn drop(&mut self) {
        rt_release_playback_claim(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_unmark_round_trip_is_idempotent() {
        // The runner thread starts unmarked; clear defensively so the test
        // starts from a known state even if reused across test binaries'
        // re-runs on the same OS thread.
        rt_unmark_current_thread();
        assert!(!rt_is_current_thread_marked());

        assert!(rt_mark_current_thread());
        assert!(rt_is_current_thread_marked());
        // Re-arming is a re-assertion, not an error state.
        assert!(rt_mark_current_thread());
        assert!(rt_is_current_thread_marked());

        assert!(!rt_unmark_current_thread());
        assert!(!rt_is_current_thread_marked());
        // Clearing an already-clear mark stays a no-op.
        assert!(!rt_unmark_current_thread());
    }

    #[test]
    fn unmarked_thread_reports_false_and_marks_are_thread_local() {
        // Fresh threads are born unmarked: the consult that the log handler
        // would use answers `false`, which keeps such a thread on the
        // synchronous `log::*` path (the pre-marking behaviour).
        let handle = std::thread::spawn(|| {
            assert!(!rt_is_current_thread_marked());
            rt_mark_current_thread();
            assert!(rt_is_current_thread_marked());
        });
        handle.join().unwrap_or_else(|_| panic!("worker panicked"));

        // TLS isolation: another thread's mark never leaks here.
        assert!(!rt_is_current_thread_marked());
    }

    #[test]
    fn playback_role_is_exclusive_and_released_off_rt() {
        let _claim_guard = PLAYBACK_CLAIM_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let owner_a = next_playback_owner_id();
        let owner_b = next_playback_owner_id();
        let _release_a = PlaybackClaimReleaseGuard(owner_a);

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            assert!(rt_mark_playback_thread(owner_a));
            assert!(rt_is_current_thread_playback());
            assert!(!rt_is_current_thread_capture());
            assert!(rt_is_current_thread_marked());
            ready_tx.send(()).expect("ready signal");
            done_rx.recv().expect("release signal");
        });
        ready_rx.recv().expect("holder ready");

        let contender = std::thread::spawn(move || {
            let granted = rt_mark_playback_thread(owner_b);
            (granted, rt_is_current_thread_marked())
        });
        assert_eq!(
            contender.join().expect("contender"),
            (false, false),
            "a second live thread must not share the playback producer"
        );

        // A rejected owner releasing its own ID must never clear owner A's claim.
        rt_release_playback_claim(owner_b);
        let third_contender = std::thread::spawn(move || rt_mark_playback_thread(owner_b));
        assert!(
            !third_contender.join().expect("third contender"),
            "rejected owner B must not release owner A's active claim"
        );

        done_tx.send(()).expect("release holder");
        holder.join().expect("holder");

        // Releasing off-RT after the owning thread stops allows a successor.
        rt_release_playback_claim(owner_a);

        let owner_c = next_playback_owner_id();
        let _release_c = PlaybackClaimReleaseGuard(owner_c);
        let successor = std::thread::spawn(move || rt_mark_playback_thread(owner_c));
        assert!(
            successor.join().expect("successor"),
            "the claim must be reusable after off-RT release"
        );
    }

    #[test]
    fn playback_claim_guard_releases_on_unwind() {
        let _claim_guard = PLAYBACK_CLAIM_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let unwind_result = std::panic::catch_unwind(|| {
            let guard = PlaybackClaimGuard::new();
            let owner_id = guard.owner_id();
            assert_ne!(owner_id, 0);
            let worker = std::thread::spawn(move || rt_mark_playback_thread(owner_id));
            assert!(worker.join().expect("worker"));
            panic!("simulated host unwind before normal teardown");
        });
        assert!(unwind_result.is_err());

        let next_guard = PlaybackClaimGuard::new();
        let next_owner = next_guard.owner_id();
        let successor = std::thread::spawn(move || rt_mark_playback_thread(next_owner));
        assert!(
            successor.join().expect("successor"),
            "guard Drop during unwind must release the claim for the next instance"
        );
    }

    #[cfg(feature = "heap-audit")]
    #[test]
    fn playback_mark_divergent_thread_is_zero_alloc() {
        use neural_amp_modeler_rs::common::alloc_audit::{
            TrackingGuard, get_alloc_count, get_dealloc_count, get_realloc_count,
        };

        let _claim_guard = PLAYBACK_CLAIM_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let owner_id = next_playback_owner_id();
        let _release = PlaybackClaimReleaseGuard(owner_id);

        let handle = std::thread::spawn(move || {
            let _guard = TrackingGuard::new();
            let claimed = rt_mark_playback_thread(owner_id);
            let is_pb = rt_is_current_thread_playback();
            let is_cap = rt_is_current_thread_capture();
            let is_marked = rt_is_current_thread_marked();
            let (allocs, deallocs, reallocs) =
                (get_alloc_count(), get_dealloc_count(), get_realloc_count());
            (
                claimed, is_pb, is_cap, is_marked, allocs, deallocs, reallocs,
            )
        });
        let (claimed, is_pb, is_cap, is_marked, allocs, deallocs, reallocs) =
            handle.join().expect("divergent playback thread");
        assert!(claimed);
        assert!(is_pb);
        assert!(!is_cap);
        assert!(is_marked);
        assert_eq!(
            allocs, 0,
            "divergent playback role marking must not allocate (no TLS Drop / __cxa_thread_atexit)"
        );
        assert_eq!(deallocs, 0, "divergent playback role marking must not free");
        assert_eq!(
            reallocs, 0,
            "divergent playback role marking must not realloc"
        );
    }

    #[test]
    fn capture_and_playback_roles_are_disjoint() {
        let _claim_guard = PLAYBACK_CLAIM_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let owner_id = next_playback_owner_id();
        let handle = std::thread::spawn(move || {
            rt_mark_current_thread();
            assert!(rt_is_current_thread_capture());
            assert!(!rt_is_current_thread_playback());
            assert!(
                !rt_mark_playback_thread(owner_id),
                "a capture-marked thread must not also take the playback role"
            );
            assert!(!rt_is_current_thread_playback());
        });
        handle.join().unwrap_or_else(|_| panic!("worker panicked"));
    }
}
