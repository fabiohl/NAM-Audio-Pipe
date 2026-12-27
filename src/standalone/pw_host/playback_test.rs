// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use super::*;
use crate::standalone::rt_setup::rt_log_mark::{
    PLAYBACK_CLAIM_TEST_LOCK, PlaybackClaimReleaseGuard, next_playback_owner_id,
    rt_is_current_thread_playback,
};
use crate::standalone::rt_setup::{rt_mark_current_thread, rt_unmark_current_thread};
use std::sync::Arc;

#[test]
fn playback_properties_isolate_volume_and_role() {
    pw::init();
    let props = create_playback_properties(256, "256/48000");
    assert_eq!(props.get(&pw::keys::MEDIA_TYPE), Some("Audio"));
    assert_eq!(props.get(&pw::keys::MEDIA_CATEGORY), Some("Playback"));
    assert_eq!(props.get(&pw::keys::MEDIA_ROLE), Some("DSP"));
    assert_eq!(
        props.get(&pw::keys::MEDIA_CLASS),
        Some("Stream/Output/Audio")
    );
    assert_eq!(props.get("node.latency"), Some("256/48000"));
    assert_eq!(props.get("channelmix.lock-volumes"), Some("true"));
    assert_eq!(props.get("state.restore-props"), Some("false"));
    assert_eq!(props.get("state.default-volume"), Some("1.0"));

    let zero_props = create_playback_properties(0, "0/48000");
    assert_eq!(zero_props.get("node.latency"), None);
    assert_eq!(zero_props.get("channelmix.lock-volumes"), Some("true"));
}

#[test]
fn unmarked_playback_thread_counts_divergence() {
    let _claim_guard = PLAYBACK_CLAIM_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let owner_id = next_playback_owner_id();
    let _release = PlaybackClaimReleaseGuard(owner_id);
    let status = Arc::new(super::super::StreamStatusFlags::new());
    let worker_status = Arc::clone(&status);
    let handle = std::thread::spawn(move || {
        rt_unmark_current_thread();
        for _ in 0..5 {
            observe_playback_thread(&worker_status, owner_id);
        }
    });
    handle.join().unwrap_or_else(|_| panic!("worker panicked"));
    assert_eq!(
        status.playback_thread_divergence.load(Ordering::Relaxed),
        5,
        "an unmarked playback thread must be counted on every quantum"
    );
}

#[test]
fn divergent_playback_thread_takes_playback_role_and_keeps_counting() {
    let _claim_guard = PLAYBACK_CLAIM_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let owner_id = next_playback_owner_id();
    let _release = PlaybackClaimReleaseGuard(owner_id);
    let status = Arc::new(super::super::StreamStatusFlags::new());
    let worker_status = Arc::clone(&status);
    let handle = std::thread::spawn(move || {
        rt_unmark_current_thread();
        for _ in 0..5 {
            observe_playback_thread(&worker_status, owner_id);
        }
        assert!(
            rt_is_current_thread_playback(),
            "the first divergent playback thread must hold the playback role"
        );
    });
    handle.join().unwrap_or_else(|_| panic!("worker panicked"));
    assert_eq!(
        status.playback_thread_divergence.load(Ordering::Relaxed),
        5,
        "the playback role must not stop divergence telemetry"
    );
}

#[test]
fn playback_on_the_marked_rt_thread_is_not_divergent() {
    let _claim_guard = PLAYBACK_CLAIM_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let owner_id = next_playback_owner_id();
    let status = Arc::new(super::super::StreamStatusFlags::new());
    let worker_status = Arc::clone(&status);
    let handle = std::thread::spawn(move || {
        rt_mark_current_thread();
        for _ in 0..5 {
            observe_playback_thread(&worker_status, owner_id);
        }
        assert!(!rt_is_current_thread_playback());
        rt_unmark_current_thread();
    });
    handle.join().unwrap_or_else(|_| panic!("worker panicked"));
    assert_eq!(
        status.playback_thread_divergence.load(Ordering::Relaxed),
        0,
        "the marked capture data thread must not report divergence"
    );
}

#[test]
fn limiter_rate_resolution_prefers_negotiated_then_last_known_then_fallback() {
    let ss = super::super::StreamStatusFlags::default();
    ss.playback_negotiated_rate.store(0, Ordering::Release);
    ss.last_known_rate.store(0, Ordering::Release);
    assert_eq!(resolve_playback_sample_rate(&ss), 48_000);
    ss.last_known_rate.store(44_100, Ordering::Release);
    assert_eq!(resolve_playback_sample_rate(&ss), 44_100);
    ss.playback_negotiated_rate.store(96_000, Ordering::Release);
    assert_eq!(resolve_playback_sample_rate(&ss), 96_000);
}

#[test]
fn limiter_swap_prepares_off_rt_and_updates_latency_on_rate_change() {
    let (install_prod, mut install_cons) = rtrb::RingBuffer::<Box<OutputLimiter>>::new(2);
    let (mut retired_prod, retired_cons) = rtrb::RingBuffer::<Box<OutputLimiter>>::new(2);
    let initial_rate = 44_100;
    let initial_latency =
        OutputLimiter::with_policy(initial_rate, OutputLimitPolicy::TruePeak).latency_samples();
    let mut control = PlaybackLimiterControl::new(
        install_prod,
        retired_cons,
        initial_rate,
        OutputLimitPolicy::TruePeak,
    );
    let mut current = OutputLimiter::with_policy(initial_rate, OutputLimitPolicy::TruePeak);
    let mut pending_retire = OffRtBoxSlot::empty();

    control.sync_for_rate(initial_rate);
    assert!(
        install_cons.is_empty(),
        "same rate must not allocate a swap"
    );

    control.sync_for_rate(48_000);
    let expected_48 =
        OutputLimiter::with_policy(48_000, OutputLimitPolicy::TruePeak).latency_samples();
    assert_ne!(expected_48, initial_latency);
    assert_eq!(
        install_cons.slots(),
        1,
        "a prepared limiter waits in the install ring until the RT swap"
    );
    assert_eq!(current.latency_samples(), initial_latency);
    assert!(try_install_prepared_limiter(
        &mut current,
        &mut install_cons,
        &mut retired_prod,
        &mut pending_retire,
    ));
    assert_eq!(current.latency_samples(), expected_48);
    let retired = control.retired.pop().expect("old limiter returned off-RT");
    assert_eq!(retired.latency_samples(), initial_latency);
    drop(retired);
    control.drain_retired();

    control.sync_for_rate(96_000);
    assert!(try_install_prepared_limiter(
        &mut current,
        &mut install_cons,
        &mut retired_prod,
        &mut pending_retire,
    ));
    let latency_96 =
        OutputLimiter::with_policy(96_000, OutputLimitPolicy::TruePeak).latency_samples();
    assert_eq!(current.latency_samples(), latency_96);
    assert!(pending_retire.is_none());
    let retired_48 = control
        .retired
        .pop()
        .expect("48 kHz limiter retired off-RT");
    assert_eq!(retired_48.latency_samples(), expected_48);
}

#[test]
fn off_rt_box_slot_drops_inner_on_teardown_and_blocks_swap_when_retired_full() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    {
        let mut slot = OffRtBoxSlot::empty();
        assert!(!core::mem::needs_drop::<
            Option<core::mem::ManuallyDrop<Box<OutputLimiter>>>,
        >());
        slot.store_assuming_empty(Box::new(DropFlag(Arc::clone(&dropped))));
        assert!(!dropped.load(Ordering::Acquire));
    }
    assert!(
        dropped.load(Ordering::Acquire),
        "OffRtBoxSlot must free its inner box on off-RT teardown"
    );

    let (mut install_prod, mut install_cons) = rtrb::RingBuffer::<Box<OutputLimiter>>::new(1);
    let (mut retired_prod, mut retired_cons) = rtrb::RingBuffer::<Box<OutputLimiter>>::new(1);
    let mut current = OutputLimiter::with_policy(44_100, OutputLimitPolicy::TruePeak);
    let latency_44 = current.latency_samples();
    let mut pending_retire = OffRtBoxSlot::empty();

    // Fill retired ring and park one pending limiter: subsequent swaps must fail-closed.
    retired_prod
        .push(Box::new(OutputLimiter::with_policy(
            48_000,
            OutputLimitPolicy::TruePeak,
        )))
        .expect("retired ring accepts first element");
    pending_retire.store_assuming_empty(Box::new(OutputLimiter::with_policy(
        96_000,
        OutputLimitPolicy::TruePeak,
    )));
    install_prod
        .push(Box::new(OutputLimiter::with_policy(
            48_000,
            OutputLimitPolicy::TruePeak,
        )))
        .expect("install ring accepts candidate");

    assert!(!try_install_prepared_limiter(
        &mut current,
        &mut install_cons,
        &mut retired_prod,
        &mut pending_retire,
    ));
    assert_eq!(current.latency_samples(), latency_44);
    assert!(!pending_retire.is_none());

    // Drain retired ring: pending limiter flushes first without overwriting current.
    drop(retired_cons.pop().expect("pop pre-filled element"));
    assert!(!try_install_prepared_limiter(
        &mut current,
        &mut install_cons,
        &mut retired_prod,
        &mut pending_retire,
    ));
    assert!(pending_retire.is_none());
    let flushed = retired_cons.pop().expect("pending limiter flushed");
    assert_eq!(flushed.sample_rate(), 96_000);
}
