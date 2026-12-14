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
//! playback producer at a time, and the claim is released when that thread
//! exits. Each role owns its own off-RT log ring, so every SPSC producer keeps
//! a single writer.
//!
//! # Consultation contract
//!
//! `rt_is_current_thread_marked` is one TLS load plus a branch: no lock, no
//! allocation, no syscall — valid on the RT thread at any time. The TLS cell
//! is const-initialized (`Cell<bool>` has no `Drop`), so access compiles to a
//! direct thread-storage read without lazy-init machinery.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};

/// Process-wide claim on the playback role: at most one live thread holds it.
static PLAYBACK_CLAIMED: AtomicBool = AtomicBool::new(false);

/// Releases the playback claim when the owning thread exits.
struct PlaybackClaim(Cell<bool>);

impl Drop for PlaybackClaim {
    fn drop(&mut self) {
        if self.0.replace(false) {
            PLAYBACK_CLAIMED.store(false, Ordering::Release);
        }
    }
}

thread_local! {
    /// Per-thread mark: `true` on any RT data thread (capture or playback).
    /// Const-initialized so access needs no lazy-init check.
    static RT_MARK: Cell<bool> = const { Cell::new(false) };
    /// Per-thread role: `true` only on the playback RT thread.
    static PLAYBACK_ROLE: Cell<bool> = const { Cell::new(false) };
    static PLAYBACK_CLAIM: PlaybackClaim = const { PlaybackClaim(Cell::new(false)) };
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

/// Grants the playback RT role to the calling thread.
///
/// Returns `true` when the calling thread holds the playback role afterwards.
/// Returns `false` when another live thread already holds it, or when the
/// calling thread is the capture-marked RT thread (a thread holds one role).
/// A refused thread stays unmarked and keeps the synchronous log path.
pub fn rt_mark_playback_thread() -> bool {
    if PLAYBACK_ROLE.with(Cell::get) {
        return true;
    }
    if RT_MARK.with(Cell::get) {
        return false;
    }
    if PLAYBACK_CLAIMED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    PLAYBACK_CLAIM.with(|claim| claim.0.set(true));
    PLAYBACK_ROLE.with(|role| role.set(true));
    RT_MARK.with(|mark| mark.set(true));
    true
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
    PLAYBACK_ROLE.with(|role| role.set(false));
    PLAYBACK_CLAIM.with(|claim| {
        if claim.0.replace(false) {
            PLAYBACK_CLAIMED.store(false, Ordering::Release);
        }
    });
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

#[inline]
pub fn rt_is_current_thread_marked() -> bool {
    RT_MARK.with(Cell::get)
}

/// Serializes tests that claim the process-wide playback role or depend on it.
#[cfg(test)]
pub(crate) static PLAYBACK_CLAIM_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
    fn playback_role_is_exclusive_and_released_with_its_thread() {
        let _claim_guard = PLAYBACK_CLAIM_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            assert!(rt_mark_playback_thread());
            assert!(rt_is_current_thread_playback());
            assert!(!rt_is_current_thread_capture());
            assert!(rt_is_current_thread_marked());
            ready_tx.send(()).expect("ready signal");
            done_rx.recv().expect("release signal");
        });
        ready_rx.recv().expect("holder ready");

        let contender = std::thread::spawn(|| {
            let granted = rt_mark_playback_thread();
            (granted, rt_is_current_thread_marked())
        });
        assert_eq!(
            contender.join().expect("contender"),
            (false, false),
            "a second live thread must not share the playback producer"
        );

        done_tx.send(()).expect("release holder");
        holder.join().expect("holder");

        let successor = std::thread::spawn(rt_mark_playback_thread);
        assert!(
            successor.join().expect("successor"),
            "the claim must be released when its thread exits"
        );
    }

    #[test]
    fn capture_and_playback_roles_are_disjoint() {
        let _claim_guard = PLAYBACK_CLAIM_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let handle = std::thread::spawn(|| {
            rt_mark_current_thread();
            assert!(rt_is_current_thread_capture());
            assert!(!rt_is_current_thread_playback());
            assert!(
                !rt_mark_playback_thread(),
                "a capture-marked thread must not also take the playback role"
            );
            assert!(!rt_is_current_thread_playback());
        });
        handle.join().unwrap_or_else(|_| panic!("worker panicked"));
    }
}
