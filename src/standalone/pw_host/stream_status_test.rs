// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use super::*;
use std::sync::Arc;

#[cfg(any(feature = "testing", feature = "heap-audit"))]
#[test]
fn e2e_exact_reservoir_resolves_distinct_percentiles() {
    // The log-linear histogram can collapse p50/p99/p999 onto the same bucket
    // edge; the exact reservoir must keep distinct samples distinct.
    let status = StreamStatusFlags::new();
    for v in 1..=1000u64 {
        status.e2e_exact.record(v);
    }
    let p50 = status.e2e_exact.percentile_exact(0.50);
    let p99 = status.e2e_exact.percentile_exact(0.99);
    let p999 = status.e2e_exact.percentile_exact(0.999);
    assert!(
        p50 < p99 && p99 < p999,
        "exact percentiles must be distinct when the samples differ: {p50} < {p99} < {p999}"
    );
}

#[cfg(any(feature = "testing", feature = "heap-audit"))]
#[test]
fn e2e_exact_reservoir_resets_to_empty() {
    let status = StreamStatusFlags::new();
    status.e2e_exact.record(1_000);
    assert_eq!(status.e2e_exact.len(), 1);
    status.e2e_exact.reset();
    assert_eq!(status.e2e_exact.len(), 0);
}

#[test]
fn applied_latency_pair_coherent_snapshot() {
    let status = StreamStatusFlags::new();
    assert_eq!(status.read_applied_latency_pair(), (0, 0));

    status.update_resampler_latency(32);
    assert_eq!(status.read_applied_latency_pair(), (32, 0));
    assert_eq!(status.applied_resampler_latency.load(Ordering::Acquire), 32);

    status.update_cabsim_latency(128);
    assert_eq!(status.read_applied_latency_pair(), (32, 128));
    assert_eq!(status.applied_cabsim_latency.load(Ordering::Acquire), 128);

    status.update_resampler_latency(0);
    assert_eq!(status.read_applied_latency_pair(), (0, 128));

    status.update_cabsim_latency(0);
    assert_eq!(status.read_applied_latency_pair(), (0, 0));
}

#[test]
fn applied_latencies_coherent_seqlock_snapshot() {
    let status = StreamStatusFlags::new();
    assert_eq!(status.read_applied_latencies(), (0, 0, 0));

    status.update_resampler_latency(32);
    assert_eq!(status.read_applied_latencies(), (32, 0, 0));

    status.update_cabsim_latency(128);
    assert_eq!(status.read_applied_latencies(), (32, 128, 0));

    status.update_oversample_latency(12);
    assert_eq!(status.read_applied_latencies(), (32, 128, 12));

    status.update_oversample_latency(18);
    assert_eq!(status.read_applied_latencies(), (32, 128, 18));

    status.update_resampler_latency(0);
    assert_eq!(status.read_applied_latencies(), (0, 128, 18));

    status.update_oversample_latency(0);
    assert_eq!(status.read_applied_latencies(), (0, 128, 0));

    status.update_cabsim_latency(0);
    assert_eq!(status.read_applied_latencies(), (0, 0, 0));
}

#[test]
fn reset_format_contract_rearms_a_fresh_instance() {
    let status = StreamStatusFlags::new();
    status.capture_format_ok.store(0, Ordering::Relaxed);
    status.playback_format_ok.store(0, Ordering::Relaxed);
    status.format_contract_ok.store(0, Ordering::Relaxed);
    assert!(!status.is_audio_unmuted());

    status.reset_format_contract();

    assert_eq!(status.capture_format_ok.load(Ordering::Relaxed), 1);
    assert_eq!(status.playback_format_ok.load(Ordering::Relaxed), 1);
    assert_eq!(status.format_contract_ok.load(Ordering::Relaxed), 1);
}

#[test]
fn transition_hides_the_epoch_until_the_latch_state_is_final() {
    let status = StreamStatusFlags::new();
    let before = status.bridge_epoch();
    assert_eq!(status.stable_unmuted_epoch(), Some(before));

    let changed = status.publish_transition(|s| {
        assert_eq!(
            s.bridge_epoch() % 2,
            1,
            "epoch must be odd inside the section"
        );
        assert_eq!(s.stable_unmuted_epoch(), None);
        s.playback_active.store(0, Ordering::Relaxed);
        true
    });

    assert!(changed);
    let after = status.bridge_epoch();
    assert_eq!(after, before + 2);
    assert_eq!(after % 2, 0);
    assert_eq!(status.stable_unmuted_epoch(), None);
    status.playback_active.store(1, Ordering::Relaxed);
    assert_eq!(status.stable_unmuted_epoch(), Some(after));
}

#[test]
fn unchanged_transition_keeps_the_epoch() {
    let status = StreamStatusFlags::new();
    let before = status.bridge_epoch();

    let changed = status.publish_transition(|s| s.capture_active.swap(1, Ordering::AcqRel) != 1);

    assert!(!changed);
    assert_eq!(status.bridge_epoch(), before);
    assert_eq!(status.stable_unmuted_epoch(), Some(before));
}

#[test]
fn invalidation_keeps_an_in_flight_transition_odd() {
    let status = StreamStatusFlags::new();
    status.publish_transition(|s| {
        s.invalidate_bridge_epoch();
        assert_eq!(s.bridge_epoch() % 2, 1);
        true
    });
    assert_eq!(status.bridge_epoch() % 2, 0);
    let stable = status.bridge_epoch();
    status.invalidate_bridge_epoch();
    assert_eq!(status.bridge_epoch(), stable + 2);
    assert_eq!(status.stable_unmuted_epoch(), Some(stable + 2));
}

#[test]
fn capture_cycle_lookup_returns_the_geometry_of_its_own_generation() {
    let status = StreamStatusFlags::new();
    status.publish_capture_cycle(7_000, 44_100, 64, 0, 0, false);
    status.publish_capture_cycle(8_000, 96_000, 128, 0, 0, false);
    assert_eq!(
        status.lookup_capture_cycle(7_000),
        Some(CaptureCycleStamp {
            class: E2eCycleClass::Normal,
            rate: 44_100,
            n_samples: 64,
        })
    );
    assert_eq!(status.lookup_capture_cycle(9_000), None);
}

#[test]
fn playback_quantum_bumps_are_not_lost_under_contention() {
    let status = Arc::new(StreamStatusFlags::new());
    let mut handles = Vec::new();
    for _ in 0..4 {
        let status = Arc::clone(&status);
        handles.push(std::thread::spawn(move || {
            for _ in 0..10_000 {
                status.bump_playback_quantums(u32::MAX);
            }
        }));
    }
    for handle in handles {
        handle.join().expect("playback quantum writer panicked");
    }
    assert_eq!(
        status.playback_quantums.load(Ordering::Relaxed),
        40_000,
        "fetch_update must not lose concurrent increments"
    );
}

#[test]
fn playback_quantum_bump_saturates_and_resets() {
    let status = StreamStatusFlags::new();
    for _ in 0..8 {
        status.bump_playback_quantums(4);
    }
    assert_eq!(status.playback_quantums.load(Ordering::Relaxed), 4);
    status.reset_playback_quantums();
    assert_eq!(status.playback_quantums.load(Ordering::Relaxed), 0);
}

#[test]
fn playback_trigger_errors_start_at_zero_and_reset_per_instance() {
    let status = StreamStatusFlags::new();
    assert_eq!(status.playback_trigger_errors.load(Ordering::Relaxed), 0);
    status
        .playback_trigger_errors
        .fetch_add(3, Ordering::Relaxed);
    assert_eq!(status.playback_trigger_errors.load(Ordering::Relaxed), 3);
    status.reset_playback_trigger_errors();
    assert_eq!(status.playback_trigger_errors.load(Ordering::Relaxed), 0);
}

#[test]
fn e2e_deadline_is_derived_from_rate_and_quantum() {
    for rate in [44_100u32, 48_000, 96_000] {
        for n_samples in [32u32, 64, 128, 256, 512] {
            let expected = (n_samples as u64 * 1_000_000_000) / rate as u64;
            assert_eq!(
                StreamStatusFlags::e2e_deadline_nanos(rate, n_samples),
                Some(expected),
                "deadline must be n_samples/rate for rate={rate} n={n_samples}"
            );
        }
    }
    assert_eq!(StreamStatusFlags::e2e_deadline_nanos(0, 64), None);
    assert_eq!(StreamStatusFlags::e2e_deadline_nanos(48_000, 0), None);
}

#[test]
fn e2e_violation_boundary_is_strictly_greater_than_deadline() {
    let status = StreamStatusFlags::new();
    let (rate, n_samples) = (48_000u32, 64u32);
    let deadline = StreamStatusFlags::e2e_deadline_nanos(rate, n_samples)
        .expect("stream geometry must yield a deadline");

    status.record_e2e_cycle(E2eCycleClass::Normal, deadline, rate, n_samples);
    let normal = &status.e2e_class_metrics[E2eCycleClass::Normal.index()];
    assert_eq!(normal.count(), 1);
    assert_eq!(normal.violations(), 0, "e2e == deadline is not a violation");
    assert_eq!(normal.max_ns(), deadline);
    assert_eq!(
        status.e2e_deadline_ns.load(Ordering::Relaxed),
        deadline,
        "the stored deadline must match the stream-derived period"
    );

    status.record_e2e_cycle(E2eCycleClass::Normal, deadline + 1, rate, n_samples);
    assert_eq!(normal.count(), 2);
    assert_eq!(normal.violations(), 1, "e2e > deadline is a violation");
    assert_eq!(normal.max_ns(), deadline + 1);
}

#[test]
fn capture_cycle_classification_uses_signals_and_fixed_precedence() {
    assert_eq!(
        StreamStatusFlags::classify_capture_cycle(true, true, true),
        E2eCycleClass::Renegotiation
    );
    assert_eq!(
        StreamStatusFlags::classify_capture_cycle(false, true, true),
        E2eCycleClass::Swap
    );
    assert_eq!(
        StreamStatusFlags::classify_capture_cycle(false, false, true),
        E2eCycleClass::Recording
    );
    assert_eq!(
        StreamStatusFlags::classify_capture_cycle(false, false, false),
        E2eCycleClass::Normal
    );

    let status = StreamStatusFlags::new();
    status.publish_capture_cycle(1_000, 48_000, 128, 0, 0, false);
    assert_eq!(
        status.lookup_capture_cycle(1_000).map(|stamp| stamp.class),
        Some(E2eCycleClass::Normal)
    );

    status.publish_capture_cycle(2_000, 48_000, 128, 0, 0, true);
    assert_eq!(
        status.lookup_capture_cycle(2_000).map(|stamp| stamp.class),
        Some(E2eCycleClass::Recording)
    );

    status.publish_capture_cycle(3_000, 48_000, 128, 0, 1, false);
    assert_eq!(
        status.lookup_capture_cycle(3_000).map(|stamp| stamp.class),
        Some(E2eCycleClass::Swap)
    );

    status.publish_capture_cycle(4_000, 44_100, 128, 0, 0, false);
    assert_eq!(
        status.lookup_capture_cycle(4_000).map(|stamp| stamp.class),
        Some(E2eCycleClass::Renegotiation)
    );

    status.publish_capture_cycle(5_000, 44_100, 128, 1, 0, false);
    assert_eq!(
        status.lookup_capture_cycle(5_000).map(|stamp| stamp.class),
        Some(E2eCycleClass::Swap)
    );

    status.publish_capture_cycle(6_000, 96_000, 128, 2, 1, true);
    assert_eq!(
        status.lookup_capture_cycle(6_000).map(|stamp| stamp.class),
        Some(E2eCycleClass::Renegotiation)
    );
    assert_eq!(
        status.lookup_capture_cycle(9_999).map(|stamp| stamp.class),
        None
    );
}

#[test]
fn e2e_cycle_metrics_route_counts_max_and_violations_per_class() {
    let status = StreamStatusFlags::new();
    let (rate, n_samples) = (48_000u32, 128u32);
    let deadline = StreamStatusFlags::e2e_deadline_nanos(rate, n_samples)
        .expect("stream geometry must yield a deadline");

    for class in E2eCycleClass::ALL {
        status.record_e2e_cycle(class, deadline, rate, n_samples);
        status.record_e2e_cycle(class, deadline + 1, rate, n_samples);
    }

    for class in E2eCycleClass::ALL {
        let metrics = &status.e2e_class_metrics[class.index()];
        assert_eq!(metrics.count(), 2, "count for {class:?}");
        assert_eq!(metrics.max_ns(), deadline + 1, "max for {class:?}");
        assert_eq!(metrics.violations(), 1, "violations for {class:?}");
    }
    assert_eq!(
        status.e2e_hist.total_count(),
        E2eCycleClass::COUNT as u64 * 2
    );
}

#[test]
fn e2e_cycle_metrics_start_empty_and_reset() {
    let status = StreamStatusFlags::new();
    for class in E2eCycleClass::ALL {
        let metrics = &status.e2e_class_metrics[class.index()];
        assert_eq!(metrics.count(), 0);
        assert_eq!(metrics.max_ns(), 0);
        assert_eq!(metrics.violations(), 0);
        assert_eq!(metrics.hist.get_percentile(0.99), 0);
    }
    assert_eq!(status.e2e_deadline_ns.load(Ordering::Relaxed), 0);
    assert_eq!(
        status.lookup_capture_cycle(1_000).map(|stamp| stamp.class),
        None
    );

    let (rate, n_samples) = (48_000u32, 64u32);
    let deadline = StreamStatusFlags::e2e_deadline_nanos(rate, n_samples).unwrap();
    status.record_e2e_cycle(E2eCycleClass::Recording, deadline + 1, rate, n_samples);
    assert_eq!(status.e2e_hist.total_count(), 1);

    for metrics in &status.e2e_class_metrics {
        metrics.reset();
    }
    status.e2e_hist.reset();
    status.e2e_deadline_ns.store(0, Ordering::Relaxed);
    for class in E2eCycleClass::ALL {
        let metrics = &status.e2e_class_metrics[class.index()];
        assert_eq!(metrics.count(), 0);
        assert_eq!(metrics.max_ns(), 0);
        assert_eq!(metrics.violations(), 0);
    }
    assert_eq!(status.e2e_deadline_ns.load(Ordering::Relaxed), 0);
}

#[test]
fn e2e_cycle_with_unknown_geometry_records_without_violation() {
    let status = StreamStatusFlags::new();
    status.record_e2e_cycle(E2eCycleClass::Swap, 12_345, 0, 64);
    let metrics = &status.e2e_class_metrics[E2eCycleClass::Swap.index()];
    assert_eq!(metrics.count(), 1);
    assert_eq!(metrics.violations(), 0);
    assert_eq!(status.e2e_deadline_ns.load(Ordering::Relaxed), 0);

    status.record_e2e_cycle(E2eCycleClass::Swap, 12_345, 48_000, 0);
    assert_eq!(metrics.count(), 2);
    assert_eq!(metrics.violations(), 0);
    assert_eq!(status.e2e_deadline_ns.load(Ordering::Relaxed), 0);

    // Missing/overwritten capture-cycle geometry is attributed to its own
    // GAP bucket, never to Normal, and never gets a deadline or violation.
    status.record_e2e_cycle(E2eCycleClass::Unattributed, 12_345, 0, 0);
    let unattributed = &status.e2e_class_metrics[E2eCycleClass::Unattributed.index()];
    assert_eq!(unattributed.count(), 1);
    assert_eq!(unattributed.violations(), 0);
    assert_eq!(unattributed.max_ns(), 12_345);
    assert_eq!(
        status.e2e_class_metrics[E2eCycleClass::Normal.index()].count(),
        0
    );
    assert_eq!(status.e2e_deadline_ns.load(Ordering::Relaxed), 0);
}
