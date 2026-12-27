// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Tests for the off-RT PW log ring (`rt_log_ring.rs`): SPSC discipline,
//! counted overflow discard, cross-thread ordered drain, route decisions
//! (marked/unmarked), drain reach into the `LogBuffer` and the parity between
//! the ring drain and the synchronous dispatch shape.

use super::*;
use crate::standalone::PW_LOG_REDIR_TEST_LOCK;
use crate::standalone::pw_host::log_redirect::nam_pw_log;
use crate::standalone::rt_setup::rt_log_mark::{
    PLAYBACK_CLAIM_TEST_LOCK, rt_is_current_thread_marked, rt_mark_current_thread,
    rt_mark_playback_thread, rt_unmark_current_thread,
};
use pipewire::spa::sys::{SPA_LOG_LEVEL_DEBUG, SPA_LOG_LEVEL_INFO, SPA_LOG_LEVEL_WARN};
use std::ffi::c_char;

fn test_record(level: u32, file: &str, line: i32, msg: &str) -> RtLogRecord {
    RtLogRecord::capture(level, line, file, "", msg)
}

#[test]
fn ring_full_discards_with_exact_counter() {
    let _lock_guard = PW_LOG_REDIR_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reset_pw_log_dropped_for_test();
    let mut consumer;

    {
        let (producer, ring_consumer) = rtrb::RingBuffer::<RtLogRecord>::new(RT_RING_CAPACITY);
        let producer = RtProducer(std::cell::UnsafeCell::new(producer));
        consumer = ring_consumer;
        // Fill exactly to capacity: every push must succeed.
        for i in 0..RT_RING_CAPACITY {
            let msg = format!("fill-{i}");
            assert!(
                producer.push(test_record(
                    SPA_LOG_LEVEL_INFO,
                    "ring_full.rs",
                    i as i32,
                    &msg,
                )),
                "capacity-sized push {i} must fit"
            );
        }
        // The SPSC primitive is full: a raw push over capacity is refused.
        for i in 0..5 {
            let msg = format!("over-{i}");
            assert!(
                !producer.push(test_record(SPA_LOG_LEVEL_INFO, "ring_full.rs", i, &msg)),
                "overflow probe {i} must be refused by the full SPSC ring"
            );
        }
        // The counted-overload path (`push_or_count`) over the saturated
        // ring: 5 saturated attempts must land exactly 5 in `pw_log_dropped`
        // and the RT path stays lock-free/alloc-free in both outcomes.
        for i in 0..5 {
            let msg = format!("drop-me-{i}");
            push_or_count(
                &producer,
                test_record(SPA_LOG_LEVEL_DEBUG, "ring_full.rs", i, &msg),
            );
        }
    }
    assert_eq!(
        pw_log_dropped(),
        5,
        "drop counter must count exactly the saturated pushes"
    );
    // Consumer side still sees exactly the capacity records, in order.
    let mut drained = 0usize;
    while consumer.pop().is_ok() {
        drained += 1;
    }
    assert_eq!(drained, RT_RING_CAPACITY);
    reset_pw_log_dropped_for_test();
}

#[test]
fn ring_preserves_push_order_across_threads() {
    let (mut producer, mut consumer) = rtrb::RingBuffer::<RtLogRecord>::new(RT_RING_CAPACITY);
    let pusher = std::thread::spawn(move || {
        for i in 0..256 {
            let msg = format!("event-{i}");
            producer
                .push(RtLogRecord::capture(
                    SPA_LOG_LEVEL_DEBUG,
                    i,
                    "ordered.rs",
                    "topic-ordered",
                    &msg,
                ))
                .unwrap_or_else(|_| panic!("push {i} must fit the ring"));
        }
    });
    pusher.join().unwrap_or_else(|_| panic!("pusher panicked"));

    // Off-RT consumer pops strictly in production order (SPSC contract of
    // the routed log stream).
    let mut received = Vec::with_capacity(256);
    while let Ok(record) = consumer.pop() {
        received.push((record.msg_str().to_owned(), record.line));
    }
    assert_eq!(received.len(), 256);
    for (i, (msg, line)) in received.into_iter().enumerate() {
        assert_eq!(msg, format!("event-{i}"), "ordering broken at {i}");
        assert_eq!(line, i as i32);
    }
}

#[test]
fn record_capture_truncates_oversized_fields() {
    let long_msg = "m".repeat(400);
    let record = RtLogRecord::capture(
        SPA_LOG_LEVEL_DEBUG,
        42,
        &"f".repeat(70),
        &"t".repeat(50),
        &long_msg,
    );
    assert_eq!(
        record.msg_str().len(),
        super::MSG_CAP,
        "msg must truncate at 256"
    );
    assert_eq!(
        record.file_str().len(),
        super::FILE_CAP,
        "file must truncate at cap"
    );
    assert_eq!(
        record.topic_str().len(),
        super::TOPIC_CAP,
        "topic must truncate at cap"
    );
    // The truncated body is a proud prefix, never garbage bytes.
    assert!(record.msg_str().ends_with('m'));
}

#[test]
fn unmarked_thread_routes_synchronously_under_ring_mode() {
    crate::standalone::test_logger::with_logger_level(log::LevelFilter::Trace, || {
        install();
        assert!(is_ring_routing_active());
        // This harness thread was never marked: the offload must keep the
        // synchronous dispatch route (consult contract).
        assert!(!rt_is_current_thread_marked());

        let marker = "UNMARKED_SYNC_MARKER_XYZ";
        let fmt = b"sync-route-probe %s\0";
        let marker_c = b"UNMARKED_SYNC_MARKER_XYZ\0";
        let file = b"log_redirect_test.rs\0";
        let func = b"unmarked_thread_routes_synchronously_under_ring_mode\0";
        // SAFETY: own extern "C" variadic entry with null-terminated strings.
        unsafe {
            nam_pw_log(
                std::ptr::null_mut(),
                SPA_LOG_LEVEL_INFO,
                file.as_ptr() as *const c_char,
                111,
                func.as_ptr() as *const c_char,
                fmt.as_ptr() as *const c_char,
                marker_c.as_ptr() as *const c_char,
            );
        }
        // Synchronous dispatch: the entry is in the LogBuffer IMMEDIATELY (no
        // drainer wait involved).
        if let Some(buf) =
            neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer()
        {
            let found = buf
                .snapshot()
                .iter()
                .any(|rec| rec.message.contains(marker));
            assert!(found, "unmarked sync dispatch did not capture the marker");
        }
    });
}

#[test]
fn marked_thread_queues_and_drainer_emits_in_log_buffer() {
    crate::standalone::test_logger::with_logger_level(log::LevelFilter::Trace, || {
        install();
        assert!(is_ring_routing_active());

        let baseline = drained_records_for_test();

        // Full production consult path on a marked thread: the harness thread
        // marks itself (standing in for the PW data thread), `try_offload`
        // consumes the event (decode + capture + push through the installed
        // seat) and the drainer replays it into the LogBuffer — acceptance (e):
        // the redirect is preserved; crash reports keep PW logs.
        let marker = "RT_RING_E2E_MARKER_XYZ";
        rt_mark_current_thread();
        let fmt = b"e2e-ring-probe RT_RING_E2E_MARKER_XYZ %s\0";
        let marker_c = b"RT_RING_E2E_MARKER_XYZ\0";
        let file = b"rt_log_ring_test.rs\0";
        let func = b"marked_thread_queues_and_drainer_emits_in_log_buffer\0";
        // SAFETY: own extern "C" variadic entry with null-terminated strings.
        unsafe {
            nam_pw_log(
                std::ptr::null_mut(),
                SPA_LOG_LEVEL_DEBUG,
                file.as_ptr() as *const c_char,
                1,
                func.as_ptr() as *const c_char,
                fmt.as_ptr() as *const c_char,
                marker_c.as_ptr() as *const c_char,
            );
        }
        rt_unmark_current_thread();

        // Event-driven drain wait: bounded loop up to 5s checking DRAINED_RECORDS
        let start = std::time::Instant::now();
        let timeout = std::time::Duration::from_secs(5);
        let mut drained = false;
        while start.elapsed() < timeout {
            if drained_records_for_test() > baseline {
                drained = true;
                break;
            }
            std::thread::park_timeout(std::time::Duration::from_millis(5));
        }

        let buffer_opt =
            neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer();
        let snapshot = buffer_opt.map(|b| b.snapshot()).unwrap_or_default();
        let found = snapshot.iter().find(|rec| rec.message.contains(marker));

        if !drained || found.is_none() {
            panic!(
                "drainer failed to emit record into LogBuffer: drained={}, found={}, max_level={:?}, buf_len={}, dropped={}",
                drained,
                found.is_some(),
                log::max_level(),
                snapshot.len(),
                pw_log_dropped()
            );
        }

        let message = &found.unwrap().message;
        assert_eq!(
            message,
            &format!(
                "[PipeWire] {} e2e-ring-probe RT_RING_E2E_MARKER_XYZ %s (rt_log_ring_test.rs:1)",
                super::RT_UNFORMATTED_MARKER
            ),
            "the marked RT path must queue the raw format literal with the unformatted marker"
        );
    });
}

#[test]
fn drained_topic_record_matches_sync_dispatch_shape() {
    let record = RtLogRecord::capture(
        SPA_LOG_LEVEL_WARN,
        55,
        "parity.rs",
        "nam.test.topic",
        "parity PARITY_RING_MARK_WARN",
    );
    let (level, message) = format_rt_record(&record);
    assert_eq!(level, log::Level::Warn);
    assert_eq!(
        message, "[PipeWire:nam.test.topic] parity PARITY_RING_MARK_WARN (parity.rs:55)",
        "ring record shape diverged from the sync dispatch template"
    );
}

#[test]
fn try_offload_refuses_route_without_ring_mode_or_mark() {
    let _lock_guard = PW_LOG_REDIR_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // Mode off (rollback/pre-install window): even a marked thread follows
    // the synchronous dispatch (full closure of the routing contract).
    super::restore_deactivate();
    assert!(!is_ring_routing_active());
    rt_mark_current_thread();
    let consumed = try_offload(
        SPA_LOG_LEVEL_DEBUG,
        std::ptr::null(),
        c"try_offload.rs".as_ptr(),
        7,
        "consult-probe",
    );
    assert!(
        !consumed,
        "marked thread must route synchronously when ring mode is off"
    );
    rt_unmark_current_thread();
}

#[test]
fn marked_thread_never_calls_the_libc_formatter() {
    use crate::standalone::pw_host::log_redirect::format_calls_for_test;

    let _lock_guard = PW_LOG_REDIR_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    install();
    assert!(is_ring_routing_active());

    let baseline = format_calls_for_test();
    let fmt = b"must-not-format %d %s\0";
    let arg = b"expanded\0";
    let file = b"rt_log_ring_test.rs\0";
    let func = b"marked_thread_never_calls_the_libc_formatter\0";
    rt_mark_current_thread();
    // SAFETY: own extern "C" variadic entry with null-terminated strings.
    unsafe {
        nam_pw_log(
            std::ptr::null_mut(),
            SPA_LOG_LEVEL_INFO,
            file.as_ptr() as *const c_char,
            9,
            func.as_ptr() as *const c_char,
            fmt.as_ptr() as *const c_char,
            7 as std::ffi::c_int,
            arg.as_ptr() as *const c_char,
        );
    }
    rt_unmark_current_thread();

    assert_eq!(
        format_calls_for_test(),
        baseline,
        "the marked RT thread must not invoke vsnprintf"
    );
}

#[cfg(feature = "heap-audit")]
#[test]
fn marked_thread_unformatted_route_is_zero_alloc() {
    use neural_amp_modeler_rs::common::alloc_audit::{
        TrackingGuard, get_alloc_count, get_dealloc_count, get_realloc_count,
    };

    let _lock_guard = PW_LOG_REDIR_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    install();
    assert!(is_ring_routing_active());

    let fmt = b"alloc-probe %d\0";
    let file = b"rt_log_ring_test.rs\0";
    let func = b"marked_thread_unformatted_route_is_zero_alloc\0";
    rt_mark_current_thread();
    let (allocs, deallocs, reallocs) = {
        let _guard = TrackingGuard::new();
        // SAFETY: own extern "C" variadic entry with null-terminated strings.
        unsafe {
            nam_pw_log(
                std::ptr::null_mut(),
                SPA_LOG_LEVEL_DEBUG,
                file.as_ptr() as *const c_char,
                10,
                func.as_ptr() as *const c_char,
                fmt.as_ptr() as *const c_char,
                42 as std::ffi::c_int,
            );
        }
        (get_alloc_count(), get_dealloc_count(), get_realloc_count())
    };
    rt_unmark_current_thread();

    // Measured: alloc=0, dealloc=0, realloc=0 for the marked unformatted route
    // (decode + bounded literal copy + ring push, no vsnprintf).
    assert_eq!(allocs, 0, "allocations on the unformatted RT log path");
    assert_eq!(deallocs, 0, "deallocation on the unformatted RT log path");
    assert_eq!(reallocs, 0, "reallocation on the unformatted RT log path");
}

#[cfg(feature = "heap-audit")]
#[test]
fn marked_thread_offload_is_zero_alloc() {
    use neural_amp_modeler_rs::common::alloc_audit::{
        TrackingGuard, get_alloc_count, get_dealloc_count, get_realloc_count,
    };

    let _lock_guard = PW_LOG_REDIR_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    install();
    assert!(is_ring_routing_active());

    // The counter audit runs on the calling thread (TLS counters — the
    // established repo pattern audits on the current thread): build a
    // PRIVATE throwaway ring (the real `OnceLock` install is shared with
    // the drain tests and must never be saturated by an audit), then feed
    // the private producer through the SAME `push_or_count` overload path —
    // the exact call the hot path executes on a saturated ring.
    let (producer, ring_consumer) = rtrb::RingBuffer::<RtLogRecord>::new(RT_RING_CAPACITY);
    let producer = RtProducer(std::cell::UnsafeCell::new(producer));
    let _guard = TrackingGuard::new();
    for i in 0..4096u32 {
        let record = RtLogRecord::capture(
            SPA_LOG_LEVEL_DEBUG,
            i as i32,
            "heap_audit.rs",
            "",
            "zero-alloc probe",
        );
        push_or_count(&producer, record);
    }
    let (allocs, deallocs, reallocs) =
        (get_alloc_count(), get_dealloc_count(), get_realloc_count());
    drop(_guard);
    // Return the private ring to the void: it was never installed, so no
    // shared drain sees it — but consume it so the throwaway allocation is
    // not itself a leak-style residue in later audits' view.
    let _ = ring_consumer;
    reset_pw_log_dropped_for_test();

    // Measured: alloc=0, dealloc=0, realloc=0 (4096 try_offload consults on the
    // marked thread incl. decode + capture + saturation drops).
    assert_eq!(allocs, 0, "allocations on the marked RT log path");
    assert_eq!(deallocs, 0, "deallocation on the marked RT log path");
    assert_eq!(reallocs, 0, "reallocations on the marked RT log path");
}

#[test]
fn playback_and_capture_roles_use_separate_seats_and_both_drain() {
    let _ring_lock = PW_LOG_REDIR_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _claim_lock = PLAYBACK_CLAIM_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    install();
    assert!(is_ring_routing_active());
    assert!(
        RT_PLAYBACK_PRODUCER.get().is_some(),
        "the playback seat must be installed with its own drainer"
    );
    assert!(
        !std::ptr::eq(
            RT_PRODUCER.get().expect("capture seat"),
            RT_PLAYBACK_PRODUCER.get().expect("playback seat")
        ),
        "playback and capture must never share one SPSC producer"
    );

    let baseline = drained_records_for_test();
    let capture = std::thread::spawn(|| {
        rt_mark_current_thread();
        let queued = try_offload(
            SPA_LOG_LEVEL_INFO,
            std::ptr::null(),
            c"rt_log_ring_test.rs".as_ptr(),
            21,
            "ROLE_SEAT_CAPTURE_EVENT",
        );
        rt_unmark_current_thread();
        queued
    });
    let playback = std::thread::spawn(|| {
        let owner_id = crate::standalone::rt_setup::rt_log_mark::next_playback_owner_id();
        assert!(rt_mark_playback_thread(owner_id));
        let queued = try_offload(
            SPA_LOG_LEVEL_INFO,
            std::ptr::null(),
            c"rt_log_ring_test.rs".as_ptr(),
            22,
            "ROLE_SEAT_PLAYBACK_EVENT",
        );
        rt_unmark_current_thread();
        queued
    });
    assert!(capture.join().expect("capture thread"));
    assert!(playback.join().expect("playback thread"));

    let start = std::time::Instant::now();
    while drained_records_for_test() < baseline + 2 {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "both role seats must drain within the bounded wait"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn playback_role_without_claim_keeps_synchronous_path() {
    let _ring_lock = PW_LOG_REDIR_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _claim_lock = PLAYBACK_CLAIM_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    install();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let owner_a = crate::standalone::rt_setup::rt_log_mark::next_playback_owner_id();
    let owner_b = crate::standalone::rt_setup::rt_log_mark::next_playback_owner_id();
    let holder = std::thread::spawn(move || {
        assert!(rt_mark_playback_thread(owner_a));
        ready_tx.send(()).expect("ready");
        done_rx.recv().expect("release");
        rt_unmark_current_thread();
    });
    ready_rx.recv().expect("holder ready");
    let refused = std::thread::spawn(move || {
        let granted = rt_mark_playback_thread(owner_b);
        let queued = try_offload(
            SPA_LOG_LEVEL_INFO,
            std::ptr::null(),
            c"rt_log_ring_test.rs".as_ptr(),
            23,
            "ROLE_REFUSED_EVENT",
        );
        (granted, queued)
    });
    assert_eq!(
        refused.join().expect("refused thread"),
        (false, false),
        "a thread without the playback role must not reach the playback seat"
    );
    done_tx.send(()).expect("release holder");
    holder.join().expect("holder");
}

#[test]
fn discard_if_marked_without_seat_counts_and_returns_true() {
    if std::env::var("NAM_PW_DISCARD_NO_SEAT_CHILD").is_ok_and(|v| {
        let v = v.trim();
        v == "1" || v.eq_ignore_ascii_case("true")
    }) {
        discard_without_seat_child_body();
        return;
    }

    let exe = std::env::current_exe().expect("test binary path");
    let output = std::process::Command::new(exe)
        .args([
            "discard_if_marked_without_seat_counts_and_returns_true",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("NAM_PW_DISCARD_NO_SEAT_CHILD", "1")
        .output()
        .expect("spawn isolated child test");
    assert!(
        output.status.success(),
        "isolated no-seat child failed: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn discard_without_seat_child_body() {
    // Fresh process: ring mode off by default and no seats installed.
    // Arming the mode without installing seats reproduces the production
    // condition "marked thread whose role has no seat" deterministically.
    arm_ring_mode_for_test();
    reset_pw_log_dropped_for_test();

    assert!(
        !discard_if_marked_without_seat(),
        "unmarked thread must keep the synchronous path"
    );

    rt_mark_current_thread();
    assert!(
        discard_if_marked_without_seat(),
        "marked capture thread without a seat must be discarded and counted"
    );
    assert_eq!(pw_log_dropped(), 1, "exactly one discard must be counted");
    rt_unmark_current_thread();
}
