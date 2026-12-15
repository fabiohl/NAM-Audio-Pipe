// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use super::*;
use crate::standalone::pw_host::StreamStatusFlags;
use crate::standalone::rt_setup::affinity::{CpuSelectionReason, CpuSelectionReceipt};
use neural_amp_modeler_rs::common::diagnostics::SystemSnapshot;
use neural_amp_modeler_rs::common::spsc::{
    RT_STATUS_GC_CORRUPTED, RT_STATUS_GC_OVERFLOW, RT_STATUS_GC_TIER3, RT_STATUS_HAS_CLIPPED,
    RT_STATUS_HOST_CONTRACT_VIOLATION, RT_STATUS_HUGEPAGE_OK, RT_STATUS_IS_FADING,
    RT_STATUS_IS_SILENT, RT_STATUS_PARAM_QUEUE_BACKLOG, RT_STATUS_SLIMMABLE_RESET_FAILED,
    RT_STATUS_SLIMMABLE_SLICE_FAILED, RT_STATUS_THP_ACTIVE, RtStatusFlags,
};
use neural_amp_modeler_rs::dsp::pipeline::{DspBridge, DspBridgeReader};
use std::sync::atomic::Ordering;

fn create_test_bridge() -> Box<DspBridge> {
    DspBridge::new_boxed()
}

fn init_test_logger() -> crate::standalone::test_logger::LoggerLevelGuard {
    crate::standalone::test_logger::acquire_logger_level(log::LevelFilter::Info)
}

#[test]
fn test_poll_state_default_and_independent_instances() {
    let state1 = PollState::default();
    assert!(!state1.hugepage_synced);
    assert_eq!(state1.telemetry_throttle, 0);

    let mut state2 = PollState {
        hugepage_synced: true,
        telemetry_throttle: 42,
        ..Default::default()
    };
    assert!(state2.hugepage_synced);
    assert_eq!(state2.telemetry_throttle, 42);

    state2.telemetry_throttle = state2.telemetry_throttle.wrapping_add(1);
    assert_eq!(state2.telemetry_throttle, 43);
    assert_eq!(state1.telemetry_throttle, 0);

    // Latches default to inactive and stay independent.
    assert_eq!(state1.latches, TelemetryLatches::default());
    assert_eq!(state2.latches, TelemetryLatches::default());
    state2.latches.clipping.observe(true);
    assert!(state2.latches.clipping.active);
    assert!(!state1.latches.clipping.active);
}

#[test]
fn test_latched_signal_observe_semantics() {
    let mut latch = LatchedSignal::default();
    assert!(!latch.active);
    assert!(
        latch.observe(true),
        "first observation of an episode must emit"
    );
    assert!(!latch.observe(true), "sustained condition must not re-emit");
    assert!(!latch.observe(true));
    assert!(
        !latch.observe(false),
        "a clear observation releases the latch silently"
    );
    assert!(
        latch.observe(true),
        "a new episode after the clear must emit"
    );
    assert!(!latch.observe(false));
    assert!(!latch.observe(false));
}

#[test]
fn test_poll_rt_status_syncs_hugepage_flag_on_first_poll() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();
    let mut state = PollState::default();

    assert!(!state.hugepage_synced);

    let (silent, fading) = poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );

    assert!(!silent);
    assert!(!fading);
    assert!(
        state.hugepage_synced,
        "hugepage_synced must be set to true after first poll"
    );

    // Second poll retains true without re-syncing
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert!(state.hugepage_synced);
}

#[test]
fn test_poll_rt_status_silence_and_fading_transitions() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();
    let mut state = PollState::default();

    // Initially active
    let (silent, fading) = poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert!(!silent);
    assert!(!fading);

    // Set silent flag
    rt_status.set_flag(RT_STATUS_IS_SILENT);
    let (silent, fading) = poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert!(silent);
    assert!(!fading);

    // Set fading flag as well
    rt_status.set_flag(RT_STATUS_IS_FADING);
    let (silent, fading) = poll_rt_status(
        &rt_status,
        None,
        &sys,
        true,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert!(silent);
    assert!(fading);

    // Clear silent flag
    rt_status.clear_flag(RT_STATUS_IS_SILENT);
    let (silent, fading) = poll_rt_status(
        &rt_status,
        None,
        &sys,
        true,
        true,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert!(!silent);
    assert!(fading);
}

#[test]
fn test_poll_rt_status_telemetry_throttle_advances() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();
    let mut state = PollState::default();

    // Set dsp_cycle_time so the throttle path executes
    rt_status.dsp_cycle_time.store(15_000, Ordering::Relaxed);
    rt_status.active_rate.store(48_000, Ordering::Relaxed);
    rt_status.last_n_samples.store(64, Ordering::Relaxed);

    assert_eq!(state.telemetry_throttle, 0);

    for i in 1..=105 {
        poll_rt_status(
            &rt_status,
            None,
            &sys,
            false,
            false,
            bridge.drain_dropped_frames(),
            &mut state,
        );
        assert_eq!(state.telemetry_throttle, i as u32);
    }
}

#[test]
fn test_poll_rt_status_clears_diagnostic_flags() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();
    let mut state = PollState::default();

    rt_status.set_flag(RT_STATUS_GC_OVERFLOW);
    rt_status.set_flag(RT_STATUS_GC_TIER3);
    rt_status.set_flag(RT_STATUS_GC_CORRUPTED);
    rt_status.set_flag(RT_STATUS_SLIMMABLE_SLICE_FAILED);
    rt_status.set_flag(RT_STATUS_SLIMMABLE_RESET_FAILED);
    rt_status.set_flag(RT_STATUS_HAS_CLIPPED);
    rt_status.set_flag(RT_STATUS_HUGEPAGE_OK);
    rt_status.set_flag(RT_STATUS_THP_ACTIVE);

    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );

    assert!(!rt_status.check_flag(RT_STATUS_GC_OVERFLOW));
    assert!(!rt_status.check_flag(RT_STATUS_GC_TIER3));
    assert!(!rt_status.check_flag(RT_STATUS_GC_CORRUPTED));
    assert!(!rt_status.check_flag(RT_STATUS_SLIMMABLE_SLICE_FAILED));
    assert!(!rt_status.check_flag(RT_STATUS_SLIMMABLE_RESET_FAILED));
    assert!(!rt_status.check_flag(RT_STATUS_HAS_CLIPPED));
    assert!(!rt_status.check_flag(RT_STATUS_HUGEPAGE_OK));
    assert!(!rt_status.check_flag(RT_STATUS_THP_ACTIVE));
}

#[test]
fn test_latched_flag_emits_once_per_episode() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();
    let mut state = PollState::default();

    // The engine `LogBuffer` coalesces consecutive identical records and
    // renders them as `(repeated Nx)`, so count emissions from the rendered
    // trace instead of raw records (two episodes still yield one record, but
    // with `repeated 2x`).
    let e3101_count = || {
        let log_buf = neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer()
            .expect("LogBuffer must be initialized");
        log_buf
            .render_trace(log_buf.len())
            .lines()
            .filter(|line| line.contains("[E3101 | GC_OVERFLOW]"))
            .map(|line| {
                line.rsplit_once(" (repeated ")
                    .and_then(|(_, rest)| rest.strip_suffix("x)"))
                    .and_then(|count| count.parse::<usize>().ok())
                    .unwrap_or(1)
            })
            .sum::<usize>()
    };

    let base = e3101_count();

    // Episode 1: the RT producer keeps re-arming the flag across polls.
    rt_status.set_flag(RT_STATUS_GC_OVERFLOW);
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        e3101_count() - base,
        1,
        "first poll of the episode must emit"
    );

    rt_status.set_flag(RT_STATUS_GC_OVERFLOW);
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        e3101_count() - base,
        1,
        "sustained flag must not re-emit (2nd poll)"
    );

    rt_status.set_flag(RT_STATUS_GC_OVERFLOW);
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        e3101_count() - base,
        1,
        "sustained flag must not re-emit (3rd poll)"
    );

    // Producer stops re-arming: the latch releases without emitting.
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(e3101_count() - base, 1, "no flag set -> nothing emitted");

    // Episode 2: a new episode after the clear emits exactly once.
    rt_status.set_flag(RT_STATUS_GC_OVERFLOW);
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        e3101_count() - base,
        2,
        "a new episode after the clear must emit once"
    );
}

#[test]
fn test_latched_counter_emits_once_per_episode() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();
    let mut state = PollState::default();

    let overload_count = || {
        let log_buf = neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer()
            .expect("LogBuffer must be initialized");
        log_buf
            .snapshot()
            .iter()
            .filter(|r| r.message.contains("CPU overload"))
            .count()
    };

    let base = overload_count();

    rt_status.dsp_overloads.store(3, Ordering::Relaxed);
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(overload_count() - base, 1, "first overload poll must emit");

    rt_status.dsp_overloads.store(2, Ordering::Relaxed);
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        overload_count() - base,
        1,
        "sustained overload must not re-emit"
    );

    rt_status.dsp_overloads.store(0, Ordering::Relaxed);
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        overload_count() - base,
        1,
        "overload clear -> nothing emitted"
    );

    rt_status.dsp_overloads.store(5, Ordering::Relaxed);
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        overload_count() - base,
        2,
        "a new overload episode must emit once"
    );
}

#[test]
fn test_runtime_diagnostics_are_concise_without_bundle_headers() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();
    let mut state = PollState::default();

    rt_status.set_flag(RT_STATUS_GC_OVERFLOW);
    rt_status.set_flag(RT_STATUS_GC_CORRUPTED);
    rt_status.set_flag(RT_STATUS_PARAM_QUEUE_BACKLOG);
    rt_status.set_flag(RT_STATUS_HOST_CONTRACT_VIOLATION);
    rt_status.set_flag(RT_STATUS_HAS_CLIPPED);

    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );

    let log_buf = neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer()
        .expect("LogBuffer must be initialized");
    let records = log_buf.snapshot();

    // Runtime warnings/errors are concise `log::*` lines
    // carrying the typed code + mnemonic — never the full support bundle.
    assert!(
        records
            .iter()
            .any(|r| r.message.contains("[E3101 | GC_OVERFLOW]")),
        "GC overflow must surface as a concise [E3101 | GC_OVERFLOW] line"
    );
    assert!(
        records
            .iter()
            .any(|r| r.message.contains("[E3102 | GC_CORRUPTED]")),
        "GC corruption must surface as a concise [E3102 | GC_CORRUPTED] line"
    );
    assert!(
        records
            .iter()
            .any(|r| r.message.contains("[E3100 | PARAM_CHANNEL_FULL]")),
        "param backlog must surface as a concise [E3100 | PARAM_CHANNEL_FULL] line"
    );
    assert!(
        records.iter().any(|r| r
            .message
            .contains("[E2304 | SPA_FORMAT_CONTRACT_VIOLATION]")),
        "contract violation must surface as a concise [E2304 | SPA_FORMAT_CONTRACT_VIOLATION] line"
    );
    assert!(
        records
            .iter()
            .any(|r| r.message.contains("Clipping detected")),
        "clipping must keep its concise warning"
    );
    assert!(
        records.iter().any(|r| r.message.contains("DC offset")),
        "clipping warning must hint at model DC offset as a possible trigger"
    );

    // The retrospective `Recent Log Trace` support block is
    // reserved for `--diagnose`/`--diagnose-full` and crash reports — runtime
    // telemetry must never re-print it.
    assert!(
        !records
            .iter()
            .any(|r| r.message.contains("Recent Log Trace")),
        "runtime telemetry must not re-print the Recent Log Trace block"
    );
}

#[test]
fn test_5_stage_latency_metrics_and_telemetry_reporting() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let stream_status = StreamStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();
    let mut state = PollState::default();

    // 1. Record samples across all 5 metrics
    stream_status.capture_hist.record(1_500);
    stream_status.capture_hist.record(2_500);

    rt_status.latency_hist.record(10_000);
    rt_status.latency_hist.record(20_000);
    rt_status.dsp_cycle_time.store(20_000, Ordering::Relaxed);

    stream_status.record_hist.record(300);
    stream_status.record_hist.record(700);

    stream_status.playback_hist.record(1_200);
    stream_status.playback_hist.record(1_800);

    stream_status.e2e_hist.record(25_000);
    stream_status.e2e_hist.record(35_000);

    assert_eq!(stream_status.capture_hist.total_count(), 2);
    assert_eq!(rt_status.latency_hist.total_count(), 2);
    assert_eq!(stream_status.record_hist.total_count(), 2);
    assert_eq!(stream_status.playback_hist.total_count(), 2);
    assert_eq!(stream_status.e2e_hist.total_count(), 2);

    assert_eq!(stream_status.capture_hist.get_exact_min(), 1_500);
    assert_eq!(stream_status.capture_hist.get_mean(), 2_000);
    assert_eq!(rt_status.latency_hist.get_mean(), 15_000);
    assert_eq!(stream_status.record_hist.get_mean(), 500);
    assert_eq!(stream_status.playback_hist.get_mean(), 1_500);
    assert_eq!(stream_status.e2e_hist.get_mean(), 30_000);

    // Set throttle to 99 so the next poll triggers the 100-cycle log & reset block
    state.telemetry_throttle = 99;
    rt_status.active_rate.store(48_000, Ordering::Relaxed);
    rt_status.last_n_samples.store(64, Ordering::Relaxed);

    poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );

    assert_eq!(state.telemetry_throttle, 100);
    // After logging at throttle = 100, all 5 histograms are reset
    assert_eq!(stream_status.capture_hist.total_count(), 0);
    assert_eq!(rt_status.latency_hist.total_count(), 0);
    assert_eq!(stream_status.record_hist.total_count(), 0);
    assert_eq!(stream_status.playback_hist.total_count(), 0);
    assert_eq!(stream_status.e2e_hist.total_count(), 0);
}

/// The end-to-end capture↦playback observation uses the log-linear
/// `LatencyHistogram` (≤ 12.5 % per-bin error), so a right-skewed distribution
/// resolves **distinct** p50 and p99. The pre-migration power-of-two
/// The log-linear `LatencyHistogram` resolves distinct percentiles where the
/// removed power-of-two histogram collapsed both onto the same bin edge, hiding tail
/// regressions in the E2E gate.
#[test]
fn test_e2e_histogram_resolves_distinct_percentiles() {
    let stream_status = StreamStatusFlags::new();
    // Nominal 256/48k quantum ≈ 5.3 ms with a small tail of capture↦playback
    // misses near 9 ms (distinct octaves).
    for _ in 0..98 {
        stream_status.e2e_hist.record(5_300_000);
    }
    for _ in 0..2 {
        stream_status.e2e_hist.record(9_000_000);
    }
    let p50 = stream_status.e2e_hist.get_percentile(0.50);
    let p99 = stream_status.e2e_hist.get_percentile(0.99);
    assert!(p50 <= p99, "p50 ({p50}) must not exceed p99 ({p99})");
    assert_ne!(
        p50, p99,
        "the E2E LatencyHistogram must resolve a distinct tail percentile"
    );
}

#[test]
fn test_clamped_latency_summary_preserves_percentile_monotonicity() {
    use neural_amp_modeler_rs::dsp::telemetry::LatencyHistogram;

    let hist = LatencyHistogram::new();
    // 1_300_000 ns lands in the sub-bin whose upper edge is 1_310_720 ns:
    // the raw percentile is numerically above the exact maximum (the
    // FINDING-RES-03 `p99 > max` anomaly).
    hist.record(1_300_000);
    let raw_p999 = hist.get_percentile(0.999);
    let exact_max = hist.get_exact_max();
    assert!(
        raw_p999 > exact_max,
        "edge case requires a sub-bin upper edge above the exact max: \
         p999={raw_p999} max={exact_max}"
    );

    let summary = latency_summary(&hist);
    assert_eq!(summary.max_ns, exact_max);
    assert!(
        summary.p50_ns <= summary.p99_ns
            && summary.p99_ns <= summary.p999_ns
            && summary.p999_ns <= summary.max_ns,
        "clamped percentiles must satisfy p50 <= p99 <= p999 <= max: {:?}",
        summary
    );
    assert_eq!(summary.p999_ns, exact_max);
}

#[test]
fn test_poll_rt_status_logs_dedicated_core_for_isolated_receipt() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();

    let isolated_receipt = CpuSelectionReceipt {
        selected_cpu: 3,
        is_dedicated: true,
        package_id: Some(0),
        core_id: Some(3),
        smt_siblings: vec![3],
        is_isolated: true,
        is_nohz_full: true,
        reason: CpuSelectionReason::FullyIsolated {
            cpu: 3,
            package_id: Some(0),
            core_id: Some(3),
            smt_siblings: vec![3],
            nohz_full: true,
        },
        housekeeping_cpus: vec![0, 1, 2],
        topology: vec![],
    };

    let mut state = PollState::with_cpu_receipt(Some(isolated_receipt));
    rt_status.rt_priority.store(90, Ordering::Relaxed);
    rt_status.set_flag(neural_amp_modeler_rs::common::spsc::RT_STATUS_RT_IS_FIFO);
    rt_status
        .rt_policy
        .store(libc::SCHED_FIFO, Ordering::Relaxed);
    rt_status.rt_cpu.store(3, Ordering::Relaxed);
    rt_status.rt_tid.store(12345, Ordering::Relaxed);

    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );

    let log_buf = neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer()
        .expect("LogBuffer must be initialized");
    let records = log_buf.snapshot();
    let has_dedicated_log = records.iter().any(|r| {
        r.message.contains("Real-Time Priority: Active")
            && r.message.contains("Dedicated Core")
            && r.message.contains("FIFO")
            && r.message.contains("TID=12345")
    });
    assert!(
        has_dedicated_log,
        "LogBuffer must contain 'Dedicated Core' log for proven isolated core"
    );
}

#[test]
fn test_poll_rt_status_logs_conservative_heuristic_for_smt_receipt() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();

    let smt_receipt = CpuSelectionReceipt {
        selected_cpu: 1,
        is_dedicated: false,
        package_id: Some(0),
        core_id: Some(1),
        smt_siblings: vec![1, 3],
        is_isolated: false,
        is_nohz_full: false,
        reason: CpuSelectionReason::ConservativeHeuristic {
            cpu: 1,
            capacity: 1024,
            irq_count: 10,
            explanation: "Highest capacity with lowest IRQ load and SMT primary preference (non-isolated)",
        },
        housekeeping_cpus: vec![0, 2],
        topology: vec![],
    };

    let mut state = PollState::with_cpu_receipt(Some(smt_receipt));
    rt_status.rt_priority.store(90, Ordering::Relaxed);
    rt_status.set_flag(neural_amp_modeler_rs::common::spsc::RT_STATUS_RT_IS_FIFO);
    rt_status
        .rt_policy
        .store(libc::SCHED_FIFO, Ordering::Relaxed);
    rt_status.rt_cpu.store(1, Ordering::Relaxed);
    rt_status.rt_tid.store(12346, Ordering::Relaxed);

    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );

    let log_buf = neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer()
        .expect("LogBuffer must be initialized");
    let records = log_buf.snapshot();
    let has_heuristic_log = records.iter().any(|r| {
        r.message.contains("Real-Time Priority: Active")
            && r.message.contains("FIFO")
            && r.message.contains("TID=12346")
            && r.message.contains(
                "Highest capacity with lowest IRQ load and SMT primary preference (non-isolated)",
            )
    });
    assert!(
        has_heuristic_log,
        "LogBuffer must contain 'Real-Time Priority: Active' with typed reason for non-isolated core"
    );
}

#[test]
fn test_poll_rt_status_logs_conservative_heuristic_when_no_receipt() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();

    let mut state = PollState::default();
    rt_status.rt_priority.store(85, Ordering::Relaxed);
    rt_status.rt_policy.store(libc::SCHED_RR, Ordering::Relaxed);
    rt_status.rt_cpu.store(2, Ordering::Relaxed);
    rt_status.rt_tid.store(12347, Ordering::Relaxed);

    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );

    let log_buf = neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer()
        .expect("LogBuffer must be initialized");
    let records = log_buf.snapshot();
    let has_heuristic_log = records.iter().any(|r| {
        r.message.contains("Real-Time Priority: Active")
            && r.message.contains("RR")
            && r.message.contains("TID=12347")
            && r.message
                .contains("Conservative heuristic / unverified topology")
    });
    assert!(
        has_heuristic_log,
        "LogBuffer must contain 'Real-Time Priority: Active' fallback when receipt is None"
    );
}

#[test]
fn test_poll_rt_status_sched_rr_is_rt_and_suppresses_denied() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();

    let mut state = PollState::default();
    // RTKit/PipeWire grant: SCHED_RR with the typical priority 20, FIFO flag absent.
    rt_status.rt_priority.store(20, Ordering::Relaxed);
    rt_status.rt_policy.store(libc::SCHED_RR, Ordering::Relaxed);
    rt_status.rt_cpu.store(1, Ordering::Relaxed);
    rt_status.rt_tid.store(12348, Ordering::Relaxed);

    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );

    let log_buf = neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer()
        .expect("LogBuffer must be initialized");
    let records = log_buf.snapshot();
    let has_rr_info = records.iter().any(|r| {
        r.level == "INFO"
            && r.message.contains("Real-Time Priority: Active")
            && r.message.contains("RR")
            && r.message.contains("TID=12348")
    });
    assert!(
        has_rr_info,
        "SCHED_RR must be confirmed as valid real-time scheduling via an INFO message"
    );
    let has_false_denied = records.iter().any(|r| {
        (r.message.contains("RT_PRIORITY_DENIED") || r.message.contains("E2300"))
            && r.message.contains("TID=12348")
    });
    assert!(
        !has_false_denied,
        "E2300 / RT_PRIORITY_DENIED must never fire when SCHED_RR is the granted policy"
    );
}

#[test]
fn test_poll_rt_status_sched_other_emits_non_rt_warn() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();

    let mut state = PollState::default();
    rt_status.rt_priority.store(0, Ordering::Relaxed);
    rt_status
        .rt_policy
        .store(libc::SCHED_OTHER, Ordering::Relaxed);
    rt_status.rt_cpu.store(1, Ordering::Relaxed);
    rt_status.rt_tid.store(12349, Ordering::Relaxed);

    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );

    let log_buf = neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer()
        .expect("LogBuffer must be initialized");
    let records = log_buf.snapshot();
    let has_non_rt_warn = records.iter().any(|r| {
        r.level == "WARN"
            && r.message.contains("E2300")
            && r.message.contains("RT_PRIORITY_DENIED")
            && r.message.contains("policy = OTHER")
            && r.message.contains("TID=12349")
    });
    assert!(
        has_non_rt_warn,
        "Non-RT policy (SCHED_OTHER) must be reported as a clear WARN note advising the operator, got: {:?}",
        records
            .iter()
            .map(|r| (r.level.as_str(), r.message.as_str()))
            .collect::<Vec<_>>()
    );
    let has_sched_error = records
        .iter()
        .any(|r| r.message.contains("E2308") && r.message.contains("TID=12349"));
    assert!(
        !has_sched_error,
        "SCHED_OTHER must not produce false E2308 elevation errors"
    );
}

#[test]
fn test_poll_rt_status_non_eperm_sched_error_keeps_error() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();

    let mut state = PollState::default();
    // A genuine setsched failure must still surface as an error.
    rt_status
        .rt_sched_err
        .store(libc::EINVAL, Ordering::Relaxed);
    rt_status.rt_priority.store(0, Ordering::Relaxed);
    rt_status
        .rt_policy
        .store(libc::SCHED_OTHER, Ordering::Relaxed);
    rt_status.rt_cpu.store(1, Ordering::Relaxed);
    rt_status.rt_tid.store(12350, Ordering::Relaxed);

    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );

    let log_buf = neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer()
        .expect("LogBuffer must be initialized");
    let records = log_buf.snapshot();
    let has_hard_error = records.iter().any(|r| {
        r.level == "ERROR"
            && r.message.contains("E2308")
            && r.message.contains("errno=22")
            && r.message.contains("TID=12350")
    });
    assert!(
        has_hard_error,
        "setsched failure must keep the E2308 error report"
    );
    let has_denied_diagnostic = records.iter().any(|r| {
        r.level == "WARN"
            && (r.message.contains("RT_PRIORITY_DENIED") || r.message.contains("E2300"))
            && r.message.contains("TID=12350")
    });
    assert!(
        has_denied_diagnostic,
        "a failure landing on SCHED_OTHER must surface the \
         E2300 / RT_PRIORITY_DENIED concise warning"
    );
}

#[test]
fn test_pw_log_ring_drop_warns_once_per_episode() {
    use crate::standalone::pw_host::rt_log_ring;

    // Unified logger lock in init_test_logger() already serializes with the
    // ring tests in the same binary (LOGGER_STATE_LOCK).
    let _guard = init_test_logger();
    rt_log_ring::reset_pw_log_dropped_for_test();

    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();
    let mut state = PollState::default();

    let drop_warn_count = || {
        let log_buf = neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer()
            .expect("LogBuffer must be initialized");
        log_buf
            .snapshot()
            .iter()
            .filter(|r| r.message.contains("PipeWire log ring saturated"))
            .count()
    };

    let base = drop_warn_count();

    // Clean state: no delta, no warning.
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(drop_warn_count() - base, 0, "no saturation must not warn");

    // Saturation episode: the first delta warns once.
    rt_log_ring::bump_pw_log_dropped_for_test(3);
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        drop_warn_count() - base,
        1,
        "first saturation delta must warn"
    );

    // Continued saturation: latched — no re-emission without a clear.
    rt_log_ring::bump_pw_log_dropped_for_test(2);
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        drop_warn_count() - base,
        1,
        "continued saturation must not re-emit"
    );

    // Clear, then a fresh episode warns again exactly once.
    rt_log_ring::reset_pw_log_dropped_for_test();
    state.pw_log_dropped_last = rt_log_ring::pw_log_dropped();
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(drop_warn_count() - base, 1, "clear state must not warn");

    rt_log_ring::bump_pw_log_dropped_for_test(1);
    poll_rt_status(
        &rt_status,
        None,
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        drop_warn_count() - base,
        2,
        "a new saturation episode must emit once"
    );
    rt_log_ring::reset_pw_log_dropped_for_test();
}

/// The off-RT `prime_silence` pre-roll delivers the first
/// playback quantum through the normal wet path (no starvation), and the
/// telemetry loop suppresses bridge clock-drift drops observed inside the
/// bring-up window, accounting them only once the window closes.
#[test]
fn test_playback_bringup_preroll_suppresses_drift() {
    let _guard = init_test_logger();
    let quantum = 64usize;

    let mut bridge = create_test_bridge();
    bridge.prime_silence(quantum);

    // SAFETY: `bridge` is a valid, heap-immortal `DspBridge` allocation.
    let reader = unsafe { DspBridgeReader::new(&raw mut *bridge) };
    let stream_status = StreamStatusFlags::new();

    // First quantum: the pre-roll surfaces as a real silence block, so the
    // starvation path is never taken.
    let mut last_gen = 0u64;
    let block = reader.read_block(&mut last_gen, |l, r| (l.len(), r.len()));
    assert_eq!(
        block,
        Some((quantum, quantum)),
        "pre-rolled first quantum must deliver a block, not starve"
    );
    assert_eq!(
        stream_status
            .playback_bridge_starvation
            .load(Ordering::Relaxed),
        0,
        "pre-rolled first quantum must not count as starvation"
    );
    assert_eq!(bridge.dropped_frames.load(Ordering::Relaxed), 0);

    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let mut state = PollState::default();

    // Inside the bring-up window: a startup-ramp drop is neither accounted nor
    // warned.
    bridge.dropped_frames.store(3, Ordering::Relaxed);
    stream_status.playback_quantums.store(1, Ordering::Relaxed);
    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        stream_status.bridge_dropped_frames.load(Ordering::Relaxed),
        0,
        "bring-up drops must be suppressed"
    );

    // After the window: a real drift drop is accounted (and warns once).
    bridge.dropped_frames.store(3, Ordering::Relaxed);
    stream_status.playback_quantums.store(
        crate::standalone::pw_host::PLAYBACK_BRINGUP_QUANTUMS,
        Ordering::Relaxed,
    );
    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        stream_status.bridge_dropped_frames.load(Ordering::Relaxed),
        3,
        "post-bring-up drops must be accounted"
    );
}

#[test]
fn test_playback_bringup_delayed_poll_suppresses_startup_drops() {
    let _guard = init_test_logger();
    let bridge = create_test_bridge();
    let stream_status = StreamStatusFlags::new();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let mut state = PollState::default();

    // Real-world scenario: The audio thread progresses past the 4 bring-up quantums
    // in ~5.3 ms, so the very first telemetry poll (after 100 ms) observes
    // `playback_quantums == PLAYBACK_BRINGUP_QUANTUMS`.
    // The startup drops accumulated in the bridge during that ramp must still be suppressed.
    bridge.dropped_frames.store(1, Ordering::Relaxed);
    stream_status.playback_quantums.store(
        crate::standalone::pw_host::PLAYBACK_BRINGUP_QUANTUMS,
        Ordering::Relaxed,
    );

    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        stream_status.bridge_dropped_frames.load(Ordering::Relaxed),
        0,
        "first poll startup drops must be suppressed even if quanta reached bring-up limit"
    );
    assert!(
        state.bringup_completed,
        "bring-up must be marked completed after the initial startup drain"
    );

    // Second poll in steady state: any subsequent drops are genuine clock drift.
    bridge.dropped_frames.store(2, Ordering::Relaxed);
    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        stream_status.bridge_dropped_frames.load(Ordering::Relaxed),
        2,
        "subsequent drops after bring-up must be accounted as drift"
    );
}

#[test]
fn test_playback_bringup_early_zero_drop_poll_does_not_break_subsequent_startup_drain() {
    let _guard = init_test_logger();
    let bridge = create_test_bridge();
    let stream_status = StreamStatusFlags::new();
    let rt_status = RtStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let mut state = PollState::default();

    // Poll 1: Quanta == 0 (early poll before audio thread finishes startup processing).
    // Zero drops in bridge at this point.
    stream_status.playback_quantums.store(0, Ordering::Relaxed);
    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        stream_status.bridge_dropped_frames.load(Ordering::Relaxed),
        0
    );
    assert!(!state.bringup_completed);

    // Audio thread progresses to 4 quantums, dropping 1 frame due to pre-roll skew at quantum 2.
    bridge.dropped_frames.store(1, Ordering::Relaxed);
    stream_status.playback_quantums.store(
        crate::standalone::pw_host::PLAYBACK_BRINGUP_QUANTUMS,
        Ordering::Relaxed,
    );

    // Poll 2: Quanta reached 4. Startup drop must be drained and suppressed without false drift warning.
    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        stream_status.bridge_dropped_frames.load(Ordering::Relaxed),
        0,
        "startup drop in transition poll must be suppressed even if early poll occurred at quanta=0"
    );
    assert!(state.bringup_completed);

    // Poll 3: Steady state. Subsequent drop is real drift.
    bridge.dropped_frames.store(2, Ordering::Relaxed);
    stream_status.playback_quantums.store(8, Ordering::Relaxed);
    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert_eq!(
        stream_status.bridge_dropped_frames.load(Ordering::Relaxed),
        2,
        "subsequent drops after bring-up must be accounted as drift"
    );
}

#[test]
fn gate_transition_throttle_emits_at_most_one_line_per_second() {
    use std::time::{Duration, Instant};

    let base = Instant::now();
    let mut throttle = GateTransitionThrottle::default();

    // First transition always emits immediately (count = 1, no suppression).
    assert_eq!(throttle.observe(base), Some(1));

    // A 10 Hz flap for 3 s: 29 further transitions arrive inside the window.
    let mut emitted = 1u32;
    let mut suppressed = 0u32;
    for i in 1..=29u32 {
        let now = base + Duration::from_millis(100 * i as u64);
        match throttle.observe(now) {
            Some(_) => emitted += 1,
            None => suppressed += 1,
        }
    }
    // ~3 s at one line per second: never more than one line per second (+1).
    assert!(
        emitted <= 4,
        "expected ≤ 4 emitted lines over 3 s, got {emitted}"
    );
    assert_eq!(
        emitted + suppressed,
        30,
        "every transition is accounted for"
    );

    // The next line after a suppressed burst carries the "(×N)" count.
    let after = base + Duration::from_millis(3_200);
    let count = throttle.observe(after).expect("window elapsed → emit");
    assert!(count > 1, "suppressed transitions fold into the next line");
}

#[test]
fn gate_transition_throttle_does_not_rate_limit_spaced_transitions() {
    use std::time::{Duration, Instant};

    let base = Instant::now();
    let mut throttle = GateTransitionThrottle::default();
    assert_eq!(throttle.observe(base), Some(1));
    // Exactly one second later the next transition is emitted uncounted.
    assert_eq!(
        throttle.observe(base + Duration::from_secs(1)),
        Some(1),
        "a transition after the interval is not marked as a repeat"
    );
}

#[test]
fn latency_histogram_reset_is_per_bucket_atomic_under_concurrent_record() {
    use neural_amp_modeler_rs::dsp::telemetry::LatencyHistogram;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    // Protocol under test: the RT side only calls `record()` (fetch_add /
    // fetch_max / fetch_min per bucket), while the telemetry reader calls
    // `reset()` (swap per bucket) and `latency_summary()`. No bucket can be
    // observed torn and neither side blocks; a sample racing the sweep may be
    // dropped (best-effort reset), which this test tolerates by construction.
    let hist = Arc::new(LatencyHistogram::new());
    let stop = Arc::new(AtomicBool::new(false));

    let writer_hist = Arc::clone(&hist);
    let writer_stop = Arc::clone(&stop);
    let writer = std::thread::spawn(move || {
        let mut n = 1u64;
        while !writer_stop.load(Ordering::Relaxed) {
            writer_hist.record(n);
            n = n.wrapping_add(7) % 1_000_000 + 1;
        }
    });

    for _ in 0..512 {
        let summary = latency_summary(&*hist);
        assert!(summary.p50_ns <= summary.p99_ns);
        assert!(summary.p99_ns <= summary.p999_ns);
        assert!(summary.p999_ns <= summary.max_ns);
        hist.reset();
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap_or_else(|_| panic!("writer panicked"));

    hist.reset();
    let empty = latency_summary(&*hist);
    assert_eq!(empty.max_ns, 0);
    assert_eq!(empty.mean_ns, 0);
}

#[test]
fn playback_trigger_errors_latch_fires_once_per_episode() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let stream_status = StreamStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();
    let mut state = PollState::default();

    // Clean baseline: latch stays disarmed.
    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert!(!state.latches.playback_trigger_errors.active);
    assert_eq!(state.last_trigger_errors, 0);

    // Episode 1: trigger errors occur -> latch becomes active and records count.
    stream_status
        .playback_trigger_errors
        .fetch_add(2, Ordering::Relaxed);
    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert!(state.latches.playback_trigger_errors.active);
    assert_eq!(state.last_trigger_errors, 2);

    // Sustained errors keep latch active without re-arming until cleared.
    stream_status
        .playback_trigger_errors
        .fetch_add(1, Ordering::Relaxed);
    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert!(state.latches.playback_trigger_errors.active);
    assert_eq!(state.last_trigger_errors, 3);

    // Clean poll clears the latch so a subsequent episode can fire again.
    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert!(!state.latches.playback_trigger_errors.active);

    // Episode 2: re-triggers cleanly.
    stream_status
        .playback_trigger_errors
        .fetch_add(1, Ordering::Relaxed);
    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );
    assert!(state.latches.playback_trigger_errors.active);
    assert_eq!(state.last_trigger_errors, 4);
}

#[test]
fn test_pw_stream_timing_falls_back_to_last_known_rate_when_active_rate_is_zero() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let stream_status = StreamStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();
    let mut state = PollState {
        telemetry_throttle: 99,
        ..Default::default()
    };

    rt_status.dsp_cycle_time.store(500_000, Ordering::Relaxed);
    rt_status.last_n_samples.store(256, Ordering::Relaxed);
    // Simulate native 48 kHz session before active_rate is populated.
    stream_status
        .last_known_rate
        .store(48_000, Ordering::Relaxed);
    stream_status
        .capture_host_ticks
        .store(1024, Ordering::Relaxed);
    stream_status
        .playback_host_ticks
        .store(1024, Ordering::Relaxed);
    stream_status
        .capture_host_delay
        .store(256, Ordering::Relaxed);
    stream_status
        .playback_host_delay
        .store(128, Ordering::Relaxed);

    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );

    let log_buf = neural_amp_modeler_rs::common::diagnostics::logger::NamLogger::log_buffer()
        .expect("LogBuffer must be initialized");
    let records = log_buf.snapshot();
    assert!(
        records.iter().any(|r| {
            r.message.contains("PW Stream Timing:")
                && r.message.contains("quantum=5333 µs")
                && r.message.contains("cap_delay=5333 µs pb_delay=2666 µs")
        }),
        "PW Stream Timing must resolve quantum and delays from last_known_rate when active_rate is 0"
    );
}

#[test]
fn dsp_core_log_linear_histogram_resolves_sub_octave_p50_and_resets() {
    let _guard = init_test_logger();
    let rt_status = RtStatusFlags::new();
    let stream_status = StreamStatusFlags::new();
    let sys = SystemSnapshot::capture();
    let bridge = create_test_bridge();
    let mut state = PollState {
        telemetry_throttle: 99,
        ..Default::default()
    };

    // Both 380 µs and 480 µs fall in the single power-of-2 bucket [256 µs, 512 µs),
    // which would snap p50 to max on a power-of-two histogram; log-linear dsp_hist keeps them separate.
    for _ in 0..100 {
        stream_status.dsp_hist.record(380_000);
        rt_status.latency_hist.record(380_000);
    }
    stream_status.dsp_hist.record(480_000);
    rt_status.latency_hist.record(480_000);
    rt_status.dsp_cycle_time.store(380_000, Ordering::Relaxed);

    let summary = latency_summary(&stream_status.dsp_hist);
    assert!(
        summary.p50_ns < summary.max_ns,
        "log-linear dsp_hist must resolve p50 ({}) < max ({}) within [256us, 512us)",
        summary.p50_ns,
        summary.max_ns
    );

    let _ = poll_rt_status(
        &rt_status,
        Some(&stream_status),
        &sys,
        false,
        false,
        bridge.drain_dropped_frames(),
        &mut state,
    );

    assert_eq!(
        stream_status.dsp_hist.total_count(),
        0,
        "poll_rt_status must reset stream_status.dsp_hist on the 10s telemetry emission"
    );
    assert_eq!(rt_status.latency_hist.total_count(), 0);
}
