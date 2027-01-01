// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
#![cfg(feature = "testing")]

//! Nanosecond RT metrics harness for the PipeWire host.
//!
//! Runs exclusively in `utils/tests-long.sh` (Phases 3/4/5), never in the
//! default/quick loop. Three `#[ignore]`d gates, each
//! emitting exactly one typed `TEST_RESULT[...]` marker per run:
//!
//! - `rt_deadline_gate_10k_quantums` (filter `deadline`, Phase 3): 10 000
//!   consecutive DSP quantums under full WaveNet A1/A2 + CabSim load, timed
//!   with `CLOCK_MONOTONIC_RAW`. The quantum budget is 85% of the nominal
//!   block period. Verdict is fail-closed:
//!   `TEST_RESULT[rt_deadline]=PASS max_ns=... budget_ns=... margin_pct=...`,
//!   or `=GAP:uncalibrated_environment` when a miss happens on a noisy dev
//!   host (a calibrated isolated-core + `SCHED_FIFO` machine turns the miss
//!   into a hard failure).
//! - `rt_deadline_full` (filter `deadline`, Phase 3): 10 000 consecutive
//!   complete audio pipeline cycles covering all 4 production stages (capture SPA
//!   validation, DSP core, recording pool enqueue, playback SPA delivery) timed
//!   with `CLOCK_MONOTONIC_RAW` under an 85% nanosecond budget. Emits
//!   per-stage telemetry (`cap_p99_ns`, `dsp_p99_ns`, `rec_p99_ns`, `pb_p99_ns`,
//!   `total_p99_ns`, `max_ns`, `budget_ns`, `margin_pct`) and typed result marker:
//!   `TEST_RESULT[rt_deadline_full]=PASS max_ns=... budget_ns=... margin_pct=...`,
//!   or `=GAP:uncalibrated_environment`.
//! - `rt_jitter_gate_10k_callbacks` (filter `jitter`, Phase 4): 10 000
//!   callback dispatches at the nominal period while background I/O, cache
//!   thrash and syscall-storm threads perturb the shared CPU. Measures the
//!   absolute wakeup delay (`late_ns = t_k - next`), lost cycles, and inter-callback
//!   dispatch dispersion (secondary metric). On a certified host (single pinned
//!   isolated CPU + SCHED_FIFO), the deadline must hold (`max_late <= T`,
//!   `p99.99 <= 0.75·T`, `lost_cycles == 0`). Emits
//!   `TEST_RESULT[rt_jitter]=PASS max_late_us=... p99_late_us=...`.
//!   Without an isolated CPU the gate reports `=GAP:cpu_not_isolated` (in strict
//!   and non-strict — no false positives).
//! - `concurrent_state_interleaving_stress_16_threads` (filter `concurrent`,
//!   Phase 5): 16-thread stress over swap requests, stream-state transitions
//!   (`observe_stream_state`), simulated reconnect cycles, sample-rate
//!   renegotiation and the cooperative `SHUTDOWN` trigger. The rate workers
//!   follow the production renegotiation causality: publish → `sync_rate`
//!   observes → constructor dispatches the generation-stamped envelope, so
//!   `drain_resamplers` installs it, clears `RESAMP_SWAP_PENDING` and the RT
//!   driver keeps incrementing `frame_count`. A watcher thread
//!   samples coherent [`BackendStatusSnapshot`]s and asserts the hardened
//!   `SharedBackendStatus` machine never leaks failure state; the RT driver
//!   asserts sample-rate reads stay within the published set; the joined
//!   completion proves deadlock freedom. Emits
//!   `TEST_RESULT[concurrency_stress]=PASS ...`.
//! - `concurrent_spsc_throughput_swap_accounting` (filter `concurrent`,
//!   Phase 5): **state-machine throughput** through the
//!   production SPSC protocol — [`RtSwapHarness::into_parts`] splits the
//!   harness into its two production faces, so a single-writer producer thread
//!   pushes swap commands through the real ring buffers while the RT side runs
//!   continuous DSP quantums with per-callback accounting
//!   (applied/pops/backlog). The producer counts every push
//!   (attempted/enqueued/dropped), the RT side counts applied/superseded/
//!   deferred/pending. Emits
//!   `TEST_RESULT[spsc_throughput]=PASS dsp_quantums=... swaps_attempted=...`.
//!   The harness throughput is **never** labelled "audio callbacks".
//!
//! All timing uses `libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, ...)` and
//! absolute `clock_nanosleep` (`TIMER_ABSTIME`) sleeps bridged from the RAW
//! clock domain through the measured RAW→MONOTONIC offset — immune to NTP
//! adjustments. Environment calibration is probed from `/proc/self/status`
//! (`Cpus_allowed_list`), `/sys/devices/system/cpu/isolated` and
//! `sched_getscheduler`. `NAM_RT_STRICT=1` (propagated by
//! `utils/tests-long.sh --strict`) promotes every GAP
//! condition to a hard assertion failure AND refuses to certify a PASS
//! measured on an uncalibrated environment — a numeric pass below the limits
//! on a non-calibrated host must fail, never emit a silent pass.
//!
//! # Scope boundary versus `benches/rt_gate.rs`
//!
//! This suite is the **absolute** certification gate run by Phase 3
//! (`rt-deadline`) on an isolated core with `SCHED_FIFO`: it fails when the
//! `p99`/`max` cycle exceeds 85% of the nominal quantum period.
//! `rt_deadline_gate_10k_quantums` isolates the `RtSwapHarness` DSP loop, while
//! `rt_deadline_full` measures all four production stages (SPA capture
//! validation → DSP → recording enqueue → playback delivery) per cycle.
//!
//! `benches/rt_gate.rs` is the complementary **relative** Criterion regression
//! suite for the Pipe-owned micro-stages (SPA capture, recording enqueue,
//! `DspBridge` delivery, SPSC drain, cab/gate paths). It detects small
//! regressions between commits that stay below the absolute 85% ceiling, so
//! both mechanisms are intentional and neither replaces the other.

mod common;

use common::swap::*;
use nam_audio_pipe::recording::create_recording_transport;
use nam_audio_pipe::standalone::pw_host::output_pw::deliver_playback_pair_fail_closed;
use nam_audio_pipe::standalone::pw_host::{
    RtSwapHarness, SharedBackendStatus, handle_spa_pair_fail_closed, observe_stream_state,
    resolve_capture_chunk_window, send_recording_audio,
};
use neural_amp_modeler_rs::common::spsc::{
    RT_STATUS_NEEDS_RESAMPLER_REBUILD, RtStatusFlags, SHUTDOWN,
};
use pipewire::stream::StreamState;

use common::pmu::PmuCounters;
use common::proc::{ThreadRusage, read_thread_rusage};
use nam_audio_pipe::standalone::rt_setup::thread::configure_process_wide;
use neural_amp_modeler_rs::testing::metrics::percentile_exact;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

/// Number of DSP quantums for the deadline gate (`10 000`).
const DEADLINE_QUANTUMS: usize = 10_000;

/// Number of callback dispatches for the jitter gate (`10 000`).
const JITTER_CALLBACKS: usize = 10_000;

/// Safety ceiling for the quantum budget: 85% of the nominal
/// block period, absorbing kernel/driver overheads.
const BUDGET_FACTOR: f64 = 0.85;

/// Wall-clock window for the 16-thread concurrency model-check stress.
const STRESS_WINDOW: Duration = Duration::from_secs(3);

/// Number of concurrent model-check threads (`16`).
const MODEL_CHECK_THREADS: usize = 16;

/// Host rates the rate-renegotiation workers may publish; the RT driver
/// asserts `current_host_rate()` never leaves this set.
const VALID_RATES: [u32; 4] = [32_000, 44_100, 48_000, 96_000];

/// Active publishing window for rate workers: rate workers publish new rates
/// during the first 2 seconds of the 3-second stress window, then spend the final
/// 1 second exclusively in the constructor role so all pending rebuild requests
/// are fulfilled and settled before the test completes.
const RATE_PUBLISH_WINDOW: Duration = Duration::from_millis(2000);

/// Staggered interval between publications for an individual rate worker.
const RATE_PUBLISH_INTERVAL: Duration = Duration::from_millis(25);

/// Calibrated micro-yield sleep for the stress workers: 10–50 µs so the
/// RT driver always wins a scheduling slot on a saturated host instead of
/// starving on the harness lock against the 15 writer threads.
const WORKER_YIELD_US: u64 = 20;
// ── Nanosecond timing (CLOCK_MONOTONIC_RAW, NTP-immune) ─────────────────────

/// Reads a monotonic clock's current time in nanoseconds.
fn clock_ns(clockid: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable `libc::timespec` for the requested clock.
    let rc = unsafe { libc::clock_gettime(clockid, &mut ts) };
    assert_eq!(rc, 0, "clock_gettime({clockid}) failed with errno {rc}");
    (ts.tv_sec as u64) * 1_000_000_000 + (ts.tv_nsec as u64)
}

/// Reads the current `CLOCK_MONOTONIC_RAW` time in nanoseconds — immune to
/// NTP adjustments.
fn now_ns() -> u64 {
    clock_ns(libc::CLOCK_MONOTONIC_RAW)
}

/// Reads the current `CLOCK_MONOTONIC` time in nanoseconds.
fn mono_ns() -> u64 {
    clock_ns(libc::CLOCK_MONOTONIC)
}

/// Absolute `CLOCK_MONOTONIC_RAW` deadline converted into a `CLOCK_MONOTONIC`
/// absolute sleep.
///
/// The kernel's `clock_nanosleep` only accepts `CLOCK_REALTIME` /
/// `CLOCK_MONOTONIC` (RAW requests fail with `EOPNOTSUPP`; `timerfd_create`
/// likewise rejects RAW with `EINVAL`), so the raw deadline is translated
/// through the RAW→MONOTONIC offset measured at scheduling time. The residual
/// offset drift over a single nominal period (~1.33 ms) stays sub-microsecond
/// even at the maximum kernel slew rate, keeping the measurement NTP-immune
/// in practice. Retries on `EINTR`; a deadline already in the past returns
/// immediately.
fn sleep_until_monotonic_raw(deadline_raw_ns: u64) {
    // mono_time = raw_time + offset; convert the raw deadline into the
    // MONOTONIC domain the kernel can sleep on.
    let offset = mono_ns() as i128 - now_ns() as i128;
    let deadline_mono = (deadline_raw_ns as i128 + offset).clamp(0, i64::MAX as i128) as u64;
    let ts = libc::timespec {
        tv_sec: (deadline_mono / 1_000_000_000) as libc::time_t,
        tv_nsec: (deadline_mono % 1_000_000_000) as libc::c_long,
    };
    loop {
        // SAFETY: `ts` is a valid absolute timespec and the syscall writes no memory.
        let rc = unsafe {
            libc::clock_nanosleep(
                libc::CLOCK_MONOTONIC,
                libc::TIMER_ABSTIME,
                &ts,
                std::ptr::null_mut(),
            )
        };
        if rc == 0 {
            break;
        }
        assert_eq!(rc, libc::EINTR, "clock_nanosleep failed with errno {rc}");
    }
}

/// Cooperative sleep in nanoseconds to yield CPU time back to the kernel scheduler,
/// replenishing the RT budget (`/proc/sys/kernel/sched_rt_runtime_us`) and preventing
/// involuntary RT bandwidth throttling preemption (`nivcsw`) during synthetic stress loops.
fn rt_cooperative_microsleep(ns: u64) {
    let ts = libc::timespec {
        tv_sec: (ns / 1_000_000_000) as libc::time_t,
        tv_nsec: (ns % 1_000_000_000) as libc::c_long,
    };
    // SAFETY: `ts` is a valid timespec and the syscall writes no memory.
    unsafe {
        libc::clock_nanosleep(libc::CLOCK_MONOTONIC, 0, &ts, std::ptr::null_mut());
    }
}

/// Exact percentile of a sample series (ns), from the engine's
/// `testing::metrics::percentile_exact` (single source of truth).
fn percentile_ns(mut samples: Vec<u64>, p: f64) -> u64 {
    assert!(!samples.is_empty(), "percentile of an empty sample series");
    percentile_exact(&mut samples, p)
}

/// Population standard deviation of a sample series (ns).
fn std_dev_ns(samples: &[u64]) -> f64 {
    assert!(!samples.is_empty(), "std-dev of an empty sample series");
    let n = samples.len() as f64;
    let mean = samples.iter().map(|&s| s as f64).sum::<f64>() / n;
    let var = samples
        .iter()
        .map(|&s| (s as f64 - mean).powi(2))
        .sum::<f64>()
        / n;
    var.sqrt()
}

/// Delta of the RT thread's resource-usage counters across a measurement loop.
struct RusageDelta {
    nvcsw: u64,
    nivcsw: u64,
    minflt: u64,
}

/// Computes the per-thread rusage delta, or `None` when unavailable.
fn rusage_delta(before: Option<ThreadRusage>, after: Option<ThreadRusage>) -> Option<RusageDelta> {
    match (before, after) {
        (Some(b), Some(a)) => Some(RusageDelta {
            nvcsw: a.nvcsw.saturating_sub(b.nvcsw),
            nivcsw: a.nivcsw.saturating_sub(b.nivcsw),
            minflt: a.minflt.saturating_sub(b.minflt),
        }),
        _ => None,
    }
}

/// Formats the RT-thread rusage deltas for `RT_METRICS`, typed when absent.
fn format_rusage(delta: Option<&RusageDelta>) -> String {
    match delta {
        Some(d) => format!("nvcsw={} nivcsw={} minflt={}", d.nvcsw, d.nivcsw, d.minflt),
        None => "nvcsw=GAP:thread_rusage_unavailable nivcsw=GAP:thread_rusage_unavailable \
                 minflt=GAP:thread_rusage_unavailable"
            .to_string(),
    }
}

/// Formats the PMU IPC field for `RT_METRICS`, typed when the counters are absent.
fn format_ipc(pmu: &PmuCounters) -> String {
    match pmu.ipc() {
        Some(ipc) => format!("ipc={ipc:.2}"),
        None => {
            let reason = pmu.unavailable_reason();
            if reason.is_empty() {
                "ipc=GAP:perf_event_unavailable".to_string()
            } else {
                format!("ipc=GAP:perf_event_unavailable({reason})")
            }
        }
    }
}

// ── Environment calibration probe ────────────────────────────────────────────
//
// Delegated to `tests/common/rt_env.rs` so `rt_metrics` and `pw_integration`
// share a single definition of a calibrated RT host (pinned single isolated
// CPU + SCHED_FIFO).

use common::rt_env::RtCalibration as RtEnvironment;
use common::rt_env::try_promote_sched_fifo;

// ── Shared setup: full real-load harness (WaveNet A1/A2 + CabSim) ───────────

/// Process-wide memory hardening and thread stack prefault to prevent minor
/// page faults (`minflt`) during real-time timing loops.
fn prefault_rt_memory() {
    configure_process_wide();
    prefault_rt_stack();
}

/// Builds the harness with the real load: WaveNet A1 on L, WaveNet
/// A2 on R, stereo CabSim active, unity gains. Returns it warm (commands
/// drained, GC consumed) so the measurement loop starts from steady state.
fn real_load_harness() -> RtSwapHarness {
    let mut h = RtSwapHarness::new(SAMPLE_RATE, SAMPLE_RATE).expect("rt-metrics harness");
    h.push_load_model(
        Some(wavenet_a1()),
        Some(wavenet_a2()),
        1.0,
        1.0,
        SAMPLE_RATE,
    );
    h.push_cabsim(Some(cabsim_pair()));
    h.push_input_gain(1.0);
    h.push_output_gain(1.0);
    for _ in 0..8 {
        let mut l = [0f32; BLOCK];
        let mut r = [0f32; BLOCK];
        h.run_callback(&mut l, &mut r, BLOCK);
    }
    h.consume_gc();
    h
}

// ── 1. RT Deadline Gate (Phase 3 of tests-long.sh) ──────────────────────────

/// 10 000 consecutive DSP quantums under full real load, timed in
/// nanoseconds. Fails closed against the 85% budget; a miss on a noisy dev
/// host is a typed `GAP:uncalibrated_environment`, on a calibrated RT
/// machine a hard failure.
///
/// This gate isolates the `RtSwapHarness` DSP loop only. The complete
/// four-stage cycle is certified by [`rt_deadline_full`] below; relative
/// regression tracking between commits belongs to `benches/rt_gate.rs`, not
/// to this absolute deadline ceiling.
#[test]
#[ignore = "RT deadline gate: 10k DSP quantums under an 85% nanosecond budget — long suite only (tests-long.sh Phase 3)"]
fn rt_deadline_gate_10k_quantums() {
    if cfg!(debug_assertions) {
        eprintln!("TEST_RESULT[rt_deadline]=GAP:debug_build_measurement_invalid");
        return;
    }
    prefault_rt_memory();
    let _pm_qos = nam_audio_pipe::standalone::rt_setup::pm_qos::lock_cpu_c_states();
    let _ = try_promote_sched_fifo(80);
    let env = RtEnvironment::probe();
    if !env.sched_fifo {
        if env.strict {
            panic!("RT deadline gate FAILED: NAM_RT_STRICT=1 and SCHED_FIFO is unavailable");
        }
        eprintln!("TEST_RESULT[rt_deadline]=GAP:sched_fifo_unavailable");
        return;
    }
    let mut h = real_load_harness();
    let budget_ns = ((BLOCK as f64 / SAMPLE_RATE as f64) * 1e9 * BUDGET_FACTOR) as u64;

    let (sig_l, sig_r) = test_signal_blocks(DEADLINE_QUANTUMS);

    // Pre-fault and touch entire synthetic signal vectors so demand paging
    // is fully resolved before nanosecond timing begins.
    std::hint::black_box(sig_l.iter().copied().sum::<f32>() + sig_r.iter().copied().sum::<f32>());

    // Warm up the signal pathway so instruction and data caches (L1i/L1d)
    // and neural activation tables are hot before starting nanosecond measurement.
    for block in 0..16 {
        let mut in_l = [0f32; BLOCK];
        let mut in_r = [0f32; BLOCK];
        in_l.copy_from_slice(&sig_l[block * BLOCK..(block + 1) * BLOCK]);
        in_r.copy_from_slice(&sig_r[block * BLOCK..(block + 1) * BLOCK]);
        h.run_callback(&mut in_l, &mut in_r, BLOCK);
    }

    // Pre-allocate and commit sample buffers to physical RAM before warming caches
    // and taking rusage baseline, eliminating demand paging inside the timed loop.
    let mut samples = vec![0u64; DEADLINE_QUANTUMS];
    for s in samples.iter_mut() {
        *s = 1;
    }

    // Replenish the kernel RT bandwidth window (5% reserve per 1s period) before
    // entering the timed loop so a preceding test cannot trigger RT throttling.
    rt_cooperative_microsleep(100_000_000);

    let rusage_before = read_thread_rusage().ok();
    let pmu = PmuCounters::open();
    pmu.start();

    let mut min_ns = u64::MAX;
    let mut max_ns = 0u64;
    let mut max_block = 0usize;
    let mut sum_ns = 0u128;

    for block in 0..DEADLINE_QUANTUMS {
        let mut in_l = [0f32; BLOCK];
        let mut in_r = [0f32; BLOCK];
        in_l.copy_from_slice(&sig_l[block * BLOCK..(block + 1) * BLOCK]);
        in_r.copy_from_slice(&sig_r[block * BLOCK..(block + 1) * BLOCK]);
        let t0 = now_ns();
        h.run_callback(&mut in_l, &mut in_r, BLOCK);
        let t1 = now_ns();
        let dur = t1 - t0;
        samples[block] = dur;
        min_ns = min_ns.min(dur);
        if dur > max_ns {
            max_ns = dur;
            max_block = block;
        }
        sum_ns += dur as u128;

        // Keep intra-loop cooperative yield brief (10 µs) so C-state/cache stays hot
        // while still offering a kernel preemption point every 250 quantums.
        if (block + 1) % 250 == 0 {
            rt_cooperative_microsleep(10_000);
        }
    }
    h.consume_gc();
    pmu.stop();
    let rusage_after = read_thread_rusage().ok();

    let mean_ns = (sum_ns / DEADLINE_QUANTUMS as u128) as u64;
    let p99_ns = percentile_ns(samples.clone(), 0.99);
    let p999_ns = percentile_ns(samples.clone(), 0.999);
    let p9999_ns = percentile_ns(samples.clone(), 0.9999);
    let tail_events_gt_200us = samples.iter().filter(|&&s| s > 200_000).count();
    let rusage = rusage_delta(rusage_before, rusage_after);
    let rusage_str = format_rusage(rusage.as_ref());
    let ipc_str = format_ipc(&pmu);
    let margin_pct = (budget_ns.saturating_sub(max_ns) as f64 / budget_ns as f64) * 100.0;

    eprintln!(
        "RT_METRICS rt_deadline quantums={DEADLINE_QUANTUMS} min_ns={min_ns} mean_ns={mean_ns} \
         p99_ns={p99_ns} p999_ns={p999_ns} p9999_ns={p9999_ns} \
         tail_events_gt_200us={tail_events_gt_200us} max_ns={max_ns} (block {max_block}) \
         budget_ns={budget_ns} margin_pct={margin_pct:.1} {rusage_str} {ipc_str}"
    );

    let env_str = env.format_env();
    if max_ns <= budget_ns {
        // Under NAM_RT_STRICT=1 a PASS is only certifiable on a
        // calibrated RT environment — numbers below the budget on an
        // uncalibrated host must fail, never emit a silent pass.
        if env.strict && !env.calibrated() {
            panic!(
                "RT deadline gate FAILED: NAM_RT_STRICT=1 requires a calibrated realtime \
                 environment (single pinned isolated CPU + SCHED_FIFO) to certify a PASS; the \
                 current environment is not calibrated — refusing a silent pass on an \
                 uncalibrated host"
            );
        }
        if !env.cpu_isolated {
            eprintln!(
                "TEST_RESULT[rt_deadline]=GAP:cpu_not_isolated max_ns={max_ns} budget_ns={budget_ns} margin_pct={margin_pct:.1} {env_str}"
            );
            return;
        }
        eprintln!(
            "TEST_RESULT[rt_deadline]=PASS max_ns={max_ns} budget_ns={budget_ns} margin_pct={margin_pct:.1} {env_str}"
        );
        return;
    }

    // Deadline miss: the verdict is fail-closed on the environment. A
    // calibrated RT machine (isolated core + SCHED_FIFO) turns the miss into
    // a hard failure; a noisy/dev host reports a typed GAP; `NAM_RT_STRICT=1`
    // promotes the GAP to a failure as well.
    if env.calibrated() {
        panic!(
            "RT deadline gate FAILED: max callback {max_ns} ns exceeds the {budget_ns} ns budget \
             (mean {mean_ns} ns, p99 {p99_ns} ns) on a calibrated/RT environment — real xrun risk"
        );
    } else if env.strict {
        panic!(
            "RT deadline gate FAILED: max callback {max_ns} ns exceeds the {budget_ns} ns budget \
             (mean {mean_ns} ns, p99 {p99_ns} ns) — NAM_RT_STRICT=1 promoted this GAP to a hard \
             failure (environment is not calibrated: CPU not isolated/pinned or no SCHED_FIFO); \
             re-run on the calibrated RT host"
        );
    }
    eprintln!(
        "TEST_RESULT[rt_deadline]=GAP:uncalibrated_environment max_ns={max_ns} budget_ns={budget_ns}"
    );
}

/// 10 000 consecutive complete audio pipeline cycles (capture SPA validation,
/// DSP core, recording pool enqueue, playback SPA delivery) timed with
/// `CLOCK_MONOTONIC_RAW` under an 85% nanosecond budget.
///
/// Emits per-stage telemetry:
/// `RT_METRICS rt_deadline_full quantums=10000 cap_p99_ns=... cap_max_ns=... dsp_p99_ns=... dsp_max_ns=... rec_p99_ns=... rec_max_ns=... pb_p99_ns=... pb_max_ns=... total_p99_ns=... tail_events_gt_200us=... max_ns=... budget_ns=... margin_pct=... nvcsw=... nivcsw=... minflt=... ipc=...`
///
/// Fails closed against the budget:
/// `TEST_RESULT[rt_deadline_full]=PASS max_ns=... budget_ns=... margin_pct=... {env_str}`
/// or typed GAP on uncalibrated environment / missing SCHED_FIFO.
///
/// Absolute certification companion to [`rt_deadline_gate_10k_quantums`]:
/// that gate isolates the DSP loop, this one charges the Pipe glue stages.
/// Sub-ceiling regressions in those glue stages are tracked relatively by
/// `benches/rt_gate.rs`.
#[test]
#[ignore = "RT deadline gate (full quantum): 10k complete pipeline cycles (capture + DSP + recording + playback) under 85% budget — long suite only (tests-long.sh Phase 3)"]
fn rt_deadline_full() {
    if cfg!(debug_assertions) {
        eprintln!("TEST_RESULT[rt_deadline_full]=GAP:debug_build_measurement_invalid");
        return;
    }
    prefault_rt_memory();
    let _pm_qos = nam_audio_pipe::standalone::rt_setup::pm_qos::lock_cpu_c_states();
    let _ = try_promote_sched_fifo(80);
    let env = RtEnvironment::probe();
    if !env.sched_fifo {
        if env.strict {
            panic!("RT deadline gate (full) FAILED: NAM_RT_STRICT=1 and SCHED_FIFO is unavailable");
        }
        eprintln!("TEST_RESULT[rt_deadline_full]=GAP:sched_fifo_unavailable");
        return;
    }

    let mut h = real_load_harness();
    let bridge_reader = h.bridge_reader();
    let (mut recording_sender, mut recording_receiver) = create_recording_transport();
    let rt_status = RtStatusFlags::default();

    let budget_ns = ((BLOCK as f64 / SAMPLE_RATE as f64) * 1e9 * BUDGET_FACTOR) as u64;
    let n_bytes = BLOCK * std::mem::size_of::<f32>();
    let max_bytes = n_bytes;

    let (sig_l, sig_r) = test_signal_blocks(DEADLINE_QUANTUMS);

    // Pre-fault and touch entire synthetic signal vectors so demand paging
    // is fully resolved before nanosecond timing begins.
    std::hint::black_box(sig_l.iter().copied().sum::<f32>() + sig_r.iter().copied().sum::<f32>());

    // Capture and playback working buffers.
    let mut cap_l = [0f32; BLOCK];
    let mut cap_r = [0f32; BLOCK];
    let mut pb_l = [0f32; BLOCK];
    let mut pb_r = [0f32; BLOCK];

    let mut cap_chunk_l = pipewire::spa::sys::spa_chunk {
        offset: 0,
        size: n_bytes as u32,
        stride: std::mem::size_of::<f32>() as i32,
        flags: 0,
    };
    let mut cap_chunk_r = cap_chunk_l;
    let mut pb_chunk_l = cap_chunk_l;
    let mut pb_chunk_r = cap_chunk_l;

    let cap_ptr_l = cap_l.as_mut_ptr() as usize;
    let cap_ptr_r = cap_r.as_mut_ptr() as usize;
    let pb_ptr_l = pb_l.as_mut_ptr() as usize;
    let pb_ptr_r = pb_r.as_mut_ptr() as usize;

    let mut last_bridge_gen = 0u64;

    // Warm up the complete pipeline (16 iterations).
    for block in 0..16 {
        cap_l.copy_from_slice(&sig_l[block * BLOCK..(block + 1) * BLOCK]);
        cap_r.copy_from_slice(&sig_r[block * BLOCK..(block + 1) * BLOCK]);

        let cap_chunk_l_ptr = &raw mut cap_chunk_l;
        let cap_chunk_r_ptr = &raw mut cap_chunk_r;

        // SAFETY: `cap_chunk_*` and `cap_ptr_*` point to live owned local buffers.
        let win_l = unsafe {
            resolve_capture_chunk_window(
                cap_chunk_l_ptr,
                cap_ptr_l,
                max_bytes,
                cap_ptr_r,
                max_bytes,
                &rt_status,
            )
        };
        // SAFETY: same live owned local buffers.
        let win_r = unsafe {
            resolve_capture_chunk_window(
                cap_chunk_r_ptr,
                cap_ptr_l,
                max_bytes,
                cap_ptr_r,
                max_bytes,
                &rt_status,
            )
        };
        if let (Some((off_l, sz_l)), Some((off_r, sz_r))) = (win_l, win_r) {
            // SAFETY: same live owned local buffers.
            let _ = unsafe {
                handle_spa_pair_fail_closed(
                    cap_ptr_l,
                    max_bytes,
                    cap_chunk_l_ptr,
                    off_l,
                    sz_l,
                    cap_ptr_r,
                    max_bytes,
                    cap_chunk_r_ptr,
                    off_r,
                    sz_r,
                    &rt_status,
                )
            };
        }

        h.run_callback(&mut cap_l, &mut cap_r, BLOCK);

        send_recording_audio(&mut recording_sender, BLOCK, &cap_l, &cap_r, None);

        let pb_chunk_l_ptr = &raw mut pb_chunk_l;
        let pb_chunk_r_ptr = &raw mut pb_chunk_r;
        // SAFETY: the playback pointers/chunks are the live test buffers of this
        // iteration; the fail-closed harness validates the pair before any slice is
        // formed.
        bridge_reader.read_block(&mut last_bridge_gen, |src_l, src_r| unsafe {
            let _ = deliver_playback_pair_fail_closed(
                pb_ptr_l,
                max_bytes,
                pb_chunk_l_ptr,
                pb_ptr_r,
                max_bytes,
                pb_chunk_r_ptr,
                src_l.as_ptr(),
                src_r.as_ptr(),
                n_bytes,
                &rt_status,
            );
        });

        while let Some(in_flight) = recording_receiver.pool_consumer_mut().try_pop() {
            let _ = in_flight.release();
        }
    }

    // Pre-allocate and commit all sample buffers to physical RAM before taking rusage baseline,
    // eliminating demand paging (minor page faults) inside the timed callback loop.
    let mut cap_samples = vec![0u64; DEADLINE_QUANTUMS];
    let mut dsp_samples = vec![0u64; DEADLINE_QUANTUMS];
    let mut rec_samples = vec![0u64; DEADLINE_QUANTUMS];
    let mut pb_samples = vec![0u64; DEADLINE_QUANTUMS];
    let mut total_samples = vec![0u64; DEADLINE_QUANTUMS];

    for s in cap_samples.iter_mut() {
        *s = 1;
    }
    for s in dsp_samples.iter_mut() {
        *s = 1;
    }
    for s in rec_samples.iter_mut() {
        *s = 1;
    }
    for s in pb_samples.iter_mut() {
        *s = 1;
    }
    for s in total_samples.iter_mut() {
        *s = 1;
    }

    // Replenish the kernel RT bandwidth window and re-warm instruction/data caches
    // after buffer setup so block 0 does not absorb cold setup eviction.
    rt_cooperative_microsleep(100_000_000);
    h.run_callback(&mut cap_l, &mut cap_r, BLOCK);

    let rusage_before = read_thread_rusage().ok();
    let pmu = PmuCounters::open();
    pmu.start();

    let mut min_total_ns = u64::MAX;
    let mut max_total_ns = 0u64;
    let mut max_block = 0usize;
    let mut sum_total_ns = 0u128;

    for block in 0..DEADLINE_QUANTUMS {
        cap_l.copy_from_slice(&sig_l[block * BLOCK..(block + 1) * BLOCK]);
        cap_r.copy_from_slice(&sig_r[block * BLOCK..(block + 1) * BLOCK]);

        let cap_chunk_l_ptr = &raw mut cap_chunk_l;
        let cap_chunk_r_ptr = &raw mut cap_chunk_r;

        // Stage 1: Capture / SPA validation
        let t0 = now_ns();
        // SAFETY: `cap_chunk_*` and `cap_ptr_*` point to live owned local buffers.
        let win_l = unsafe {
            resolve_capture_chunk_window(
                cap_chunk_l_ptr,
                cap_ptr_l,
                max_bytes,
                cap_ptr_r,
                max_bytes,
                &rt_status,
            )
        };
        // SAFETY: same live owned local buffers.
        let win_r = unsafe {
            resolve_capture_chunk_window(
                cap_chunk_r_ptr,
                cap_ptr_l,
                max_bytes,
                cap_ptr_r,
                max_bytes,
                &rt_status,
            )
        };
        let spa_pair = if let (Some((off_l, sz_l)), Some((off_r, sz_r))) = (win_l, win_r) {
            // SAFETY: same live owned local buffers.
            unsafe {
                handle_spa_pair_fail_closed(
                    cap_ptr_l,
                    max_bytes,
                    cap_chunk_l_ptr,
                    off_l,
                    sz_l,
                    cap_ptr_r,
                    max_bytes,
                    cap_chunk_r_ptr,
                    off_r,
                    sz_r,
                    &rt_status,
                )
            }
        } else {
            None
        };
        let t1 = now_ns();
        let dur_cap = t1 - t0;
        assert!(
            spa_pair.is_some(),
            "capture validation failed during deadline measurement"
        );

        // Stage 2: DSP processing core
        h.run_callback(&mut cap_l, &mut cap_r, BLOCK);
        let t2 = now_ns();
        let dur_dsp = t2 - t1;

        // Stage 3: Recording pool enqueue
        send_recording_audio(&mut recording_sender, BLOCK, &cap_l, &cap_r, None);
        let t3 = now_ns();
        let dur_rec = t3 - t2;

        // Stage 4: Playback delivery
        let pb_chunk_l_ptr = &raw mut pb_chunk_l;
        let pb_chunk_r_ptr = &raw mut pb_chunk_r;
        // SAFETY: the playback pointers/chunks are the live test buffers of this
        // iteration; the fail-closed harness validates the pair before any slice is
        // formed.
        bridge_reader.read_block(&mut last_bridge_gen, |src_l, src_r| unsafe {
            let delivered = deliver_playback_pair_fail_closed(
                pb_ptr_l,
                max_bytes,
                pb_chunk_l_ptr,
                pb_ptr_r,
                max_bytes,
                pb_chunk_r_ptr,
                src_l.as_ptr(),
                src_r.as_ptr(),
                n_bytes,
                &rt_status,
            );
            assert_eq!(delivered, Some(BLOCK));
        });
        let t4 = now_ns();
        let dur_pb = t4 - t3;

        let dur_total = t4 - t0;

        // Recycle recording slot off the critical path
        while let Some(in_flight) = recording_receiver.pool_consumer_mut().try_pop() {
            let _ = in_flight.release();
        }

        cap_samples[block] = dur_cap;
        dsp_samples[block] = dur_dsp;
        rec_samples[block] = dur_rec;
        pb_samples[block] = dur_pb;
        total_samples[block] = dur_total;

        min_total_ns = min_total_ns.min(dur_total);
        if dur_total > max_total_ns {
            max_total_ns = dur_total;
            max_block = block;
        }
        sum_total_ns += dur_total as u128;

        // Keep intra-loop cooperative yield brief (10 µs) so C-state/cache stays hot
        // while still offering a kernel preemption point every 250 quantums.
        if (block + 1) % 250 == 0 {
            rt_cooperative_microsleep(10_000);
        }
    }
    h.consume_gc();
    pmu.stop();
    let rusage_after = read_thread_rusage().ok();

    let cap_p99_ns = percentile_ns(cap_samples.clone(), 0.99);
    let cap_max_ns = cap_samples.into_iter().max().unwrap_or(0);

    let dsp_p99_ns = percentile_ns(dsp_samples.clone(), 0.99);
    let dsp_max_ns = dsp_samples.into_iter().max().unwrap_or(0);

    let rec_p99_ns = percentile_ns(rec_samples.clone(), 0.99);
    let rec_max_ns = rec_samples.into_iter().max().unwrap_or(0);

    let pb_p99_ns = percentile_ns(pb_samples.clone(), 0.99);
    let pb_max_ns = pb_samples.into_iter().max().unwrap_or(0);

    let mean_total_ns = (sum_total_ns / DEADLINE_QUANTUMS as u128) as u64;
    let total_p99_ns = percentile_ns(total_samples.clone(), 0.99);
    let tail_events_gt_200us = total_samples.iter().filter(|&&s| s > 200_000).count();
    let rusage = rusage_delta(rusage_before, rusage_after);
    let rusage_str = format_rusage(rusage.as_ref());
    let ipc_str = format_ipc(&pmu);
    let margin_pct = (budget_ns.saturating_sub(max_total_ns) as f64 / budget_ns as f64) * 100.0;

    eprintln!(
        "RT_METRICS rt_deadline_full quantums={DEADLINE_QUANTUMS} \
         cap_p99_ns={cap_p99_ns} cap_max_ns={cap_max_ns} \
         dsp_p99_ns={dsp_p99_ns} dsp_max_ns={dsp_max_ns} \
         rec_p99_ns={rec_p99_ns} rec_max_ns={rec_max_ns} \
         pb_p99_ns={pb_p99_ns} pb_max_ns={pb_max_ns} \
         total_p99_ns={total_p99_ns} tail_events_gt_200us={tail_events_gt_200us} \
         max_ns={max_total_ns} (block {max_block}) \
         budget_ns={budget_ns} margin_pct={margin_pct:.1} {rusage_str} {ipc_str}"
    );

    let env_str = env.format_env();
    if max_total_ns <= budget_ns {
        if env.strict && !env.calibrated() {
            panic!(
                "RT deadline gate (full) FAILED: NAM_RT_STRICT=1 requires a calibrated realtime \
                 environment (single pinned isolated CPU + SCHED_FIFO) to certify a PASS; the \
                 current environment is not calibrated — refusing a silent pass on an \
                 uncalibrated host"
            );
        }
        if !env.cpu_isolated {
            eprintln!(
                "TEST_RESULT[rt_deadline_full]=GAP:cpu_not_isolated max_ns={max_total_ns} budget_ns={budget_ns} margin_pct={margin_pct:.1} {env_str}"
            );
            return;
        }
        eprintln!(
            "TEST_RESULT[rt_deadline_full]=PASS max_ns={max_total_ns} budget_ns={budget_ns} margin_pct={margin_pct:.1} {env_str}"
        );
        return;
    }

    if env.calibrated() {
        panic!(
            "RT deadline gate (full) FAILED: max quantum {max_total_ns} ns exceeds the {budget_ns} ns budget \
             (mean {mean_total_ns} ns, p99 {total_p99_ns} ns) on a calibrated/RT environment — real xrun risk"
        );
    } else if env.strict {
        panic!(
            "RT deadline gate (full) FAILED: max quantum {max_total_ns} ns exceeds the {budget_ns} ns budget \
             (mean {mean_total_ns} ns, p99 {total_p99_ns} ns) — NAM_RT_STRICT=1 promoted this GAP to a hard \
             failure (environment is not calibrated: CPU not isolated/pinned or no SCHED_FIFO); \
             re-run on the calibrated RT host"
        );
    }
    eprintln!(
        "TEST_RESULT[rt_deadline_full]=GAP:uncalibrated_environment max_ns={max_total_ns} budget_ns={budget_ns}"
    );
}

fn sha256_file_hex(path: &std::path::Path) -> Result<String, String> {
    use sha2::Digest;
    use std::io::Read;

    let mut file = std::fs::File::open(path)
        .map_err(|e| format!("cannot open {} for sha256: {e}", path.display()))?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn parse_dsp_sampled_blocks(stderr: &str) -> Option<u64> {
    stderr
        .lines()
        .find_map(|line| line.split("RT Latency Breakdown (10s) [").nth(1))
        .and_then(|rest| rest.split(" sampled blocks").next())
        .and_then(|num| num.trim().parse::<u64>().ok())
}

fn parse_dsp_core_max_us(stderr: &str) -> Option<u64> {
    stderr
        .lines()
        .find_map(|line| line.split("2. DSP Core:").nth(1))
        .and_then(|rest| rest.split("max=").nth(1))
        .and_then(|rest| rest.split("µs").next().or_else(|| rest.split("us").next()))
        .and_then(|num| num.trim().parse::<u64>().ok())
}

fn parse_playback_telemetry_field(stderr: &str, key: &str) -> Option<u64> {
    let prefix = format!("{key}=");
    stderr
        .lines()
        .find_map(|line| line.split("Playback telemetry:").nth(1))
        .and_then(|rest| {
            rest.split_whitespace()
                .find_map(|tok| tok.strip_prefix(&prefix))
        })
        .and_then(|num| num.parse::<u64>().ok())
}

/// Runs the preserved release artifact (`NAM_ARTIFACT_BIN`) against an isolated
/// [`common::private_pw::PrivatePipewire`] graph under real audio callbacks, checking
/// SHA-256 before and after execution and validating `2. DSP Core` max latency <= 85%
/// of the 128-sample @ 48 kHz quantum budget.
#[test]
#[ignore = "RT deadline gate for the preserved release artifact (`USE_ARTIFACT=1` in tests-long.sh Phase 3)"]
fn rt_deadline_artifact_binary() {
    let require_artifact = std::env::var("NAM_RT_REQUIRE_ARTIFACT").as_deref() == Ok("1");
    let bin_str = std::env::var("NAM_ARTIFACT_BIN").unwrap_or_default();
    let expected_sha = std::env::var("NAM_ARTIFACT_SHA256").unwrap_or_default();
    if bin_str.is_empty() || expected_sha.is_empty() {
        assert!(
            !require_artifact,
            "NAM_ARTIFACT_BIN and NAM_ARTIFACT_SHA256 must be set when NAM_RT_REQUIRE_ARTIFACT=1"
        );
        eprintln!("TEST_RESULT[rt_deadline_binary]=GAP:artifact_not_configured");
        return;
    }

    let bin_path = std::path::PathBuf::from(&bin_str);
    let sha_before = sha256_file_hex(&bin_path).expect("sha256 before artifact execution");
    assert_eq!(
        sha_before, expected_sha,
        "artifact SHA-256 mismatch before deadline execution"
    );

    let env = RtEnvironment::probe();
    if env.strict && !env.calibrated() {
        panic!(
            "RT deadline artifact gate FAILED: NAM_RT_STRICT=1 requires a calibrated realtime \
             environment (single pinned isolated CPU + SCHED_FIFO)"
        );
    }

    let pw = match common::private_pw::PrivatePipewire::start() {
        Ok(pw) => pw,
        Err(common::private_pw::PrivatePwError::BinaryMissing) => {
            assert!(
                !env.strict,
                "pipewire binary is required for rt_deadline_artifact_binary in --strict mode"
            );
            eprintln!("TEST_RESULT[rt_deadline_binary]=GAP:pipewire_binary_missing");
            return;
        }
        Err(common::private_pw::PrivatePwError::SessionManagerMissing) => {
            assert!(
                !env.strict,
                "wireplumber binary is required for rt_deadline_artifact_binary in --strict mode"
            );
            eprintln!("TEST_RESULT[rt_deadline_binary]=GAP:wireplumber_missing");
            return;
        }
        Err(e) => panic!("failed to start PrivatePipewire for rt_deadline_artifact_binary: {e:?}"),
    };

    let dir = common::temp_dir();
    let _dir_guard = common::DirGuard::new(dir.clone());
    let stderr_path = dir.join("artifact-rt-deadline.log");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create artifact stderr log");

    let mut cmd = std::process::Command::new(&bin_path);
    pw.apply_envs(&mut cmd);
    cmd.env("RUST_LOG", "info")
        .args([
            "-m",
            "tests/fixtures/models/wavenet_a1_standard.nam",
            "--cab",
            "tests/fixtures/models/cabsim_ir_pgo.wav",
            "-b",
            "128",
            "--gate",
            "off",
            "--fail-fast",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file));

    let mut child = cmd.spawn().expect("spawn nam-audio-pipe artifact");
    let pid = child.id();

    let reg_ok = pw.wait_for_nam_sink_pid(pid, Duration::from_secs(10));
    if !reg_ok {
        let _ = child.kill();
        let _ = child.wait();
        let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        panic!("artifact never registered capture sink in PrivatePipewire; stderr:\n{stderr}");
    }
    assert!(
        pw.link_nam_playback_to_null_sink(Duration::from_secs(5)),
        "failed to link NAM-Audio-Pipe-playback to Private-Null-Sink"
    );

    let wav_path = dir.join("deadline_drive.wav");
    common::generate_silent_wav(&wav_path, 20);
    let drive_node = format!("nam_deadline_drive_{pid}");
    let mut drive_cmd = std::process::Command::new("pw-play");
    pw.apply_envs(&mut drive_cmd);
    drive_cmd
        .args([
            "-P",
            &format!("node.name={drive_node} node.autoconnect=false"),
            "--volume",
            "0",
        ])
        .arg(&wav_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut drive_child = drive_cmd.spawn().expect("spawn pw-play deadline driver");
    assert!(
        common::link_tone_to_target_in_dir(
            Some(pw.dir()),
            &drive_node,
            "NAM-Audio-Pipe-input",
            Duration::from_secs(5),
        ),
        "failed to link deadline driver {drive_node} into NAM-Audio-Pipe-input"
    );

    // Wait for the 10s periodic telemetry dump (`2. DSP Core: ... max=...µs`).
    let telemetry_deadline = Instant::now() + Duration::from_secs(18);
    let mut dsp_max_us = None;
    while Instant::now() < telemetry_deadline {
        if let Ok(Some(st)) = child.try_wait() {
            let _ = drive_child.kill();
            let _ = drive_child.wait();
            let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
            panic!("artifact exited prematurely with {st:?}; stderr:\n{stderr}");
        }
        let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        if let Some(val) = parse_dsp_core_max_us(&stderr) {
            dsp_max_us = Some(val);
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let _ = drive_child.kill();
    let _ = drive_child.wait();

    // Terminate cooperatively with SIGTERM and verify teardown.
    // SAFETY: `pid` is the live child owned by `child`.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    let exit_status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < exit_deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                let st = child.wait().expect("wait killed artifact");
                let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
                panic!("artifact did not exit on SIGTERM ({st:?}); stderr:\n{stderr}");
            }
            Err(e) => panic!("try_wait failed: {e}"),
        }
    };
    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    assert!(
        exit_status.success(),
        "artifact must exit 0 on SIGTERM (got {exit_status:?}); stderr:\n{stderr}"
    );

    let sha_after = sha256_file_hex(&bin_path).expect("sha256 after artifact execution");
    assert_eq!(
        sha_after, expected_sha,
        "artifact SHA-256 changed during deadline execution"
    );

    let max_us = dsp_max_us.unwrap_or_else(|| {
        panic!(
            "artifact did not emit `2. DSP Core:` latency telemetry within 18s; stderr:\n{stderr}"
        )
    });
    let sampled_blocks = parse_dsp_sampled_blocks(&stderr).unwrap_or(0);
    let quantums = parse_playback_telemetry_field(&stderr, "quantums").unwrap_or(0);
    let starvation = parse_playback_telemetry_field(&stderr, "starvation").unwrap_or(0);
    let trigger_err = parse_playback_telemetry_field(&stderr, "trigger_err").unwrap_or(0);
    assert!(
        sampled_blocks >= 100,
        "artifact sampled too few DSP blocks ({sampled_blocks} < 100); stderr:\n{stderr}"
    );
    assert!(
        quantums > 0,
        "artifact processed 0 teardown playback quantums; stderr:\n{stderr}"
    );
    assert_eq!(
        starvation, 0,
        "artifact reported starvation={starvation}; stderr:\n{stderr}"
    );
    assert_eq!(
        trigger_err, 0,
        "artifact reported trigger_err={trigger_err}; stderr:\n{stderr}"
    );

    let max_ns = max_us.saturating_mul(1_000);
    let budget_ns = ((128.0_f64 / 48_000.0_f64) * 1e9 * BUDGET_FACTOR) as u64;
    let margin_pct = (budget_ns.saturating_sub(max_ns) as f64 / budget_ns as f64) * 100.0;
    let env_str = env.format_env();

    if max_ns <= budget_ns {
        eprintln!(
            "TEST_RESULT[rt_deadline_binary]=PASS sampled_blocks={sampled_blocks} quantums={quantums} max_ns={max_ns} \
             budget_ns={budget_ns} margin_pct={margin_pct:.1} sha256={sha_after} {env_str}"
        );
    } else if env.calibrated() || env.strict {
        panic!(
            "RT deadline artifact gate FAILED: max_ns={max_ns} > budget_ns={budget_ns} \
             (sampled_blocks={sampled_blocks}, quantums={quantums}); stderr:\n{stderr}"
        );
    } else {
        eprintln!(
            "TEST_RESULT[rt_deadline_binary]=GAP:uncalibrated_environment max_ns={max_ns} budget_ns={budget_ns}"
        );
    }
}

// ── 2. RT Jitter Gate (Phase 4 of tests-long.sh) ────────────────────────────

/// 10 000 callback dispatches at the nominal period under background
/// I/O/cache/syscall stress. Measures the inter-callback interval dispersion
/// (max / p99 / std-dev) and emits the typed PASS marker; without exclusive
/// CPU affinity the gate reports `GAP:cpu_not_isolated`.
/// RT jitter and deadline gate: measures absolute wakeup delay (`late_ns = t_k - next`),
/// detects lost cycles when delay exceeds the nominal quantum period, and records
/// inter-callback dispatch dispersion as a secondary metric under heavy background contention.
///
/// On a calibrated RT environment (single pinned isolated CPU + SCHED_FIFO), certifies deadline
/// adherence (`max_late <= T`, `p99.99 <= 0.75·T`, `lost_cycles == 0`).
/// On non-isolated environments (e.g. first permitted core on standard host), executes under
/// contention but emits `=GAP:cpu_not_isolated` (in strict and non-strict) rather than a false PASS.
#[test]
#[ignore = "RT jitter gate: absolute delay and dispatch dispersion under contention — long suite only (tests-long.sh Phase 4)"]
fn rt_jitter_gate_10k_callbacks() {
    if cfg!(debug_assertions) {
        eprintln!("TEST_RESULT[rt_jitter]=GAP:debug_build_measurement_invalid");
        return;
    }
    prefault_rt_memory();
    let _pm_qos = nam_audio_pipe::standalone::rt_setup::pm_qos::lock_cpu_c_states();
    let _ = try_promote_sched_fifo(80);
    let env = RtEnvironment::probe();
    if !env.pinned_single_cpu {
        eprintln!("TEST_RESULT[rt_jitter]=GAP:cpu_not_isolated");
        return;
    }
    if !env.sched_fifo {
        eprintln!("TEST_RESULT[rt_jitter]=GAP:sched_fifo_unavailable");
        return;
    }

    let mut h = real_load_harness();
    let nominal_ns = ((BLOCK as f64 / SAMPLE_RATE as f64) * 1e9) as u64;
    let (sig_l, sig_r) = test_signal_blocks(JITTER_CALLBACKS);

    // Background contention: I/O churn, cache thrashing and syscall storms on
    // the same affinity set as the callback thread.
    let stop = Arc::new(AtomicBool::new(false));
    let stressers: Vec<_> = (0..6)
        .map(|i| {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                // Background contention threads must run under normal scheduling
                // (SCHED_OTHER / priority 0) so the SCHED_FIFO callback thread
                // preempts them predictably rather than starving in the same FIFO queue.
                let param = libc::sched_param { sched_priority: 0 };
                // SAFETY: `param` is a valid `sched_param` and pid 0 targets the
                // calling thread.
                unsafe {
                    libc::sched_setscheduler(0, libc::SCHED_OTHER, &param);
                }
                match i % 3 {
                    0 => io_churn_loop(&stop),
                    1 => cache_thrash_loop(&stop),
                    _ => syscall_storm_loop(&stop),
                }
            })
        })
        .collect();

    // Allow background threads to complete spawning, scheduler reassignment,
    // and initial memory paging so the timing loop measures pure steady-state contention.
    std::thread::sleep(std::time::Duration::from_millis(50));

    let mut dispatch_dispersions = vec![0u64; JITTER_CALLBACKS - 1];
    let mut late_samples = vec![0u64; JITTER_CALLBACKS];
    std::hint::black_box(dispatch_dispersions.as_mut_ptr());
    std::hint::black_box(late_samples.as_mut_ptr());

    let rusage_before = read_thread_rusage().ok();
    let pmu = PmuCounters::open();
    pmu.start();

    let mut lost_cycles: u64 = 0;
    let mut next = now_ns() + nominal_ns;
    let mut prev = now_ns();

    for block in 0..JITTER_CALLBACKS {
        sleep_until_monotonic_raw(next);
        let t_k = now_ns();

        let late_ns = t_k.saturating_sub(next);
        if late_ns > nominal_ns {
            lost_cycles += 1;
            next = t_k;
        }
        late_samples[block] = late_ns;
        next += nominal_ns;

        if block > 0 {
            dispatch_dispersions[block - 1] = t_k.abs_diff(prev).abs_diff(nominal_ns);
        }
        prev = t_k;

        let mut in_l = [0f32; BLOCK];
        let mut in_r = [0f32; BLOCK];
        in_l.copy_from_slice(&sig_l[block * BLOCK..(block + 1) * BLOCK]);
        in_r.copy_from_slice(&sig_r[block * BLOCK..(block + 1) * BLOCK]);
        h.run_callback(&mut in_l, &mut in_r, BLOCK);
    }
    stop.store(true, Ordering::Release);
    for th in stressers {
        th.join().expect("background stresser panicked");
    }
    pmu.stop();
    let rusage_after = read_thread_rusage().ok();

    let max_late_ns = *late_samples.iter().max().expect("non-empty late series");
    let p99_late_ns = percentile_ns(late_samples.clone(), 0.99);
    let p999_late_ns = percentile_ns(late_samples.clone(), 0.999);
    let p9999_late_ns = percentile_ns(late_samples.clone(), 0.9999);

    let max_dispatch_dispersion_ns = dispatch_dispersions.iter().copied().max().unwrap_or(0);
    let p99_dispatch_dispersion_ns = percentile_ns(dispatch_dispersions.clone(), 0.99);
    let p999_dispatch_dispersion_ns = percentile_ns(dispatch_dispersions.clone(), 0.999);
    let p9999_dispatch_dispersion_ns = percentile_ns(dispatch_dispersions.clone(), 0.9999);
    let tail_events_gt_200us = late_samples.iter().filter(|&&d| d > 200_000).count();
    let std_dev_dispersion = std_dev_ns(&dispatch_dispersions);

    let rusage = rusage_delta(rusage_before, rusage_after);
    let rusage_str = format_rusage(rusage.as_ref());
    let ipc_str = format_ipc(&pmu);

    let budget_max_ns = nominal_ns;
    let budget_p99_ns = (nominal_ns as f64 * 0.5) as u64;
    let tail_limit_ns = std::env::var("NAM_RT_JITTER_TAIL_LIMIT_US")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|us| us * 1_000)
        .unwrap_or(nominal_ns * 3 / 4);

    let max_late_us = max_late_ns as f64 / 1e3;
    let p99_late_us = p99_late_ns as f64 / 1e3;
    let p999_late_us = p999_late_ns as f64 / 1e3;
    let p9999_late_us = p9999_late_ns as f64 / 1e3;
    let max_dispatch_dispersion_us = max_dispatch_dispersion_ns as f64 / 1e3;
    let p99_dispatch_dispersion_us = p99_dispatch_dispersion_ns as f64 / 1e3;
    let p999_dispatch_dispersion_us = p999_dispatch_dispersion_ns as f64 / 1e3;
    let p9999_dispatch_dispersion_us = p9999_dispatch_dispersion_ns as f64 / 1e3;
    let budget_max_us = budget_max_ns as f64 / 1e3;
    let budget_p99_us = budget_p99_ns as f64 / 1e3;
    let tail_limit_us = tail_limit_ns as f64 / 1e3;

    eprintln!(
        "RT_METRICS rt_jitter profile=release+testing quantums={JITTER_CALLBACKS} max_late_us={max_late_us:.1} \
         p99_late_us={p99_late_us:.1} p999_late_us={p999_late_us:.1} p9999_late_us={p9999_late_us:.1} \
         lost_cycles={lost_cycles} max_dispatch_dispersion_us={max_dispatch_dispersion_us:.1} \
         p99_dispatch_dispersion_us={p99_dispatch_dispersion_us:.1} \
         p999_dispatch_dispersion_us={p999_dispatch_dispersion_us:.1} \
         p9999_dispatch_dispersion_us={p9999_dispatch_dispersion_us:.1} \
         tail_events_gt_200us={tail_events_gt_200us} budget_max_us={budget_max_us:.1} \
         budget_p99_us={budget_p99_us:.1} tail_limit_us={tail_limit_us:.1} \
         std_dev_us={:.1} nominal_us={:.1} {rusage_str} {ipc_str}",
        std_dev_dispersion / 1e3,
        nominal_ns as f64 / 1e3,
    );

    // Without cpu_isolated, the verdict is GAP:cpu_not_isolated in strict and in non-strict.
    // Execution on "first permitted" core is valid for diagnostic measurement but can never certify PASS.
    if !env.cpu_isolated {
        let env_str = env.format_env();
        eprintln!(
            "TEST_RESULT[rt_jitter]=GAP:cpu_not_isolated profile=release+testing \
             max_late_us={max_late_us:.1} p99_late_us={p99_late_us:.1} p9999_late_us={p9999_late_us:.1} \
             lost_cycles={lost_cycles} max_dispatch_dispersion_us={max_dispatch_dispersion_us:.1} \
             tail_events_gt_200us={tail_events_gt_200us} budget_max_us={budget_max_us:.1} \
             tail_limit_us={tail_limit_us:.1} std_dev_us={:.1} {env_str}",
            std_dev_dispersion / 1e3,
        );
        return;
    }

    // Deadline certification verdict on isolated calibrated RT environment.
    let deadline_ok = max_late_ns <= budget_max_ns
        && p9999_late_ns <= tail_limit_ns
        && p99_late_ns <= budget_p99_ns
        && lost_cycles == 0;

    if deadline_ok {
        let env_str = env.format_env();
        eprintln!(
            "TEST_RESULT[rt_jitter]=PASS profile=release+testing max_late_us={max_late_us:.1} \
             p99_late_us={p99_late_us:.1} p999_late_us={p999_late_us:.1} \
             p9999_late_us={p9999_late_us:.1} lost_cycles={lost_cycles} \
             max_dispatch_dispersion_us={max_dispatch_dispersion_us:.1} \
             tail_events_gt_200us={tail_events_gt_200us} \
             budget_max_us={budget_max_us:.1} tail_limit_us={tail_limit_us:.1} \
             std_dev_us={:.1} {env_str}",
            std_dev_dispersion / 1e3,
        );
        return;
    }

    panic!(
        "RT jitter gate FAILED: deadline violation on calibrated RT environment \
         (max_late {max_late_us:.1} us vs budget {budget_max_us:.1} us, \
          p99.99 {p9999_late_us:.1} us vs tail limit {tail_limit_us:.1} us, \
          lost_cycles: {lost_cycles})"
    );
}

/// Blocking-I/O churn: open/read a kernel device repeatedly, forcing real
/// syscalls and scheduler preemption points.
fn io_churn_loop(stop: &AtomicBool) {
    let mut buf = [0u8; 8192];
    while !stop.load(Ordering::Acquire) {
        if let Ok(mut f) = std::fs::File::open("/dev/zero") {
            let _ = std::io::Read::read(&mut f, &mut buf);
        }
        std::thread::yield_now();
    }
}

/// Memory-bandwidth/cache thrashing: a 4 MiB working set with a large page
/// stride evicts the DSP model weights from the shared caches.
fn cache_thrash_loop(stop: &AtomicBool) {
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let mut idx = 0usize;
    while !stop.load(Ordering::Acquire) {
        for _ in 0..16 {
            let i = idx % buf.len();
            buf[i] = buf[i].wrapping_add(1);
            idx = idx.wrapping_add(64 * 1024);
        }
        std::thread::yield_now();
    }
}

/// Syscall storm: tight `getpid` + `yield_now` churn.
fn syscall_storm_loop(stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        // SAFETY: `getpid` takes no arguments and dereferences no memory.
        let _ = unsafe { libc::getpid() };
        std::thread::yield_now();
    }
}

// ── 3. Concurrency Interleaving Stress (Phase 5 of tests-long.sh) ─────────────

/// Deterministic step-by-step state machine interleaving exploration.
///
/// Exercises reproducible state transitions across swap requests, backend status
/// updates, resampler swaps, and cooperative shutdown without requiring nightly.
#[test]
fn deterministic_state_interleaving_exploration() {
    let _shutdown = common::ShutdownGuard::new();
    let _harness = RtSwapHarness::new(SAMPLE_RATE, SAMPLE_RATE).expect("interleaving harness");
    let status = SharedBackendStatus::new();

    // Step 1: Initial state verification
    assert!(status.snapshot().invariants_hold());

    // Step 2: Stream state transitions & status updates
    observe_stream_state(
        "capture",
        StreamState::Streaming,
        StreamState::Paused,
        &status,
    );
    observe_stream_state(
        "playback",
        StreamState::Paused,
        StreamState::Streaming,
        &status,
    );
    assert!(status.snapshot().invariants_hold());

    // Step 3: Reconnect cycle & rate renegotiation
    status.begin_reconnect(1, 3, Duration::from_millis(1));
    status.mark_running();
    assert!(status.snapshot().invariants_hold());

    // Step 4: Cooperative shutdown trigger
    SHUTDOWN.store(true, Ordering::Release);
    assert!(SHUTDOWN.load(Ordering::Acquire));
    SHUTDOWN.store(false, Ordering::Release);

    eprintln!("TEST_RESULT[deterministic_interleaving]=PASS profile=release+testing steps=4");
}

/// 16-thread stress over swap requests, stream-state transitions, simulated
/// reconnect cycles, sample-rate renegotiation and the cooperative
/// `SHUTDOWN` trigger. Proves deadlock freedom (all joins return), no
/// inconsistent sample-rate reads and no leaked failure state.
#[test]
#[ignore = "Concurrency interleaving stress: 16-thread state-machine stress — long suite only (tests-long.sh Phase 5)"]
fn concurrent_state_interleaving_stress_16_threads() {
    let _shutdown = common::ShutdownGuard::new();

    let harness = Arc::new(Mutex::new(
        RtSwapHarness::new(SAMPLE_RATE, SAMPLE_RATE).expect("model-check harness"),
    ));
    {
        let mut h = harness.lock().expect("harness lock");
        h.push_load_model(Some(linear_a()), Some(linear_b()), 1.0, 1.0, SAMPLE_RATE);
        h.push_cabsim(Some(cabsim_pair()));
    }
    let status = Arc::new(SharedBackendStatus::new());
    let stop = Arc::new(AtomicBool::new(false));
    let violation = Arc::new(AtomicBool::new(false));
    let violation_msg: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let swaps_requested = Arc::new(AtomicU64::new(0));
    let rt_callbacks_done = Arc::new(AtomicU64::new(0));
    const MIN_PROGRESS_TIMEOUT: Duration = Duration::from_secs(30);

    // Watcher: samples coherent status snapshots and asserts the machine
    // invariants under the 16-writer storm. Sleeps between samples so the
    // RT driver always wins a scheduling slot even on a saturated host.
    let watcher = {
        let status = Arc::clone(&status);
        let stop = Arc::clone(&stop);
        let violation = Arc::clone(&violation);
        let msg = Arc::clone(&violation_msg);
        std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let snap = status.snapshot();
                if !snap.invariants_hold() {
                    violation.store(true, Ordering::Release);
                    *msg.lock().expect("violation msg lock") =
                        format!("incoherent status snapshot: {snap:?}");
                    break;
                }
                std::thread::sleep(Duration::from_micros(20));
            }
        })
    };

    let mut handles = Vec::with_capacity(MODEL_CHECK_THREADS);
    let barrier = Arc::new(Barrier::new(MODEL_CHECK_THREADS + 1));

    // Shared RT status flags: lock-free observation face for the rate workers'
    // constructor role (the generation/NEEDS checks below never contend on the
    // harness mutex while the callback is unmuted).
    let rt_status_flags = harness.lock().expect("harness lock").rt_status_arc();

    // 4 swap workers: bounded bursts of model/cabsim/gain requests through
    // the producer face (serialized exactly like the production main thread).
    // Payloads are built *outside* the harness lock so the RT driver keeps a
    // fair share of the lock; each worker pushes a finite burst and exits.
    for w in 0..4 {
        let harness = Arc::clone(&harness);
        let stop = Arc::clone(&stop);
        let rt_callbacks_done = Arc::clone(&rt_callbacks_done);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            // Let the RT driver complete its first callback before contending
            // on the harness mutex (avoids startup starvation under TSan).
            while rt_callbacks_done.load(Ordering::Acquire) == 0 && !stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_micros(WORKER_YIELD_US));
            }
            let mut iter = 0u64;
            while iter < 600 && !stop.load(Ordering::Acquire) {
                match (w + iter as usize) % 4 {
                    0 => {
                        let l = linear_a();
                        let r = linear_b();
                        let mut h = harness.lock().expect("harness lock");
                        h.push_load_model(Some(l), Some(r), 1.0, 1.0, SAMPLE_RATE);
                    }
                    1 => {
                        let l = linear_a();
                        let r = linear_b();
                        let mut h = harness.lock().expect("harness lock");
                        h.push_slimmable(iter, 2, l, Some(r));
                    }
                    2 => {
                        if iter.is_multiple_of(8) {
                            let pair = cabsim_pair();
                            let mut h = harness.lock().expect("harness lock");
                            h.push_cabsim(Some(pair));
                        }
                    }
                    _ => {
                        let mult = 0.5 + 0.01 * ((iter % 100) as f32);
                        let mut h = harness.lock().expect("harness lock");
                        h.push_input_gain(mult);
                        h.push_output_gain(mult);
                    }
                }
                iter += 1;
                if iter.is_multiple_of(16) {
                    std::thread::sleep(Duration::from_micros(20));
                } else {
                    std::thread::yield_now();
                }
            }
        }));
    }

    // 4 status workers: stream-state transitions + reconnect cycles. The
    // logged `observe_stream_state` paths are exercised sparingly to keep the
    // phase log bounded; the raw transitions dominate the throughput. A short
    // sleep every 64 iterations guarantees the RT driver keeps getting CPU.
    for w in 0usize..4 {
        let status = Arc::clone(&status);
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut iter = 0u64;
            while !stop.load(Ordering::Acquire) {
                let stream = if w.is_multiple_of(2) {
                    "capture"
                } else {
                    "playback"
                };
                if iter.is_multiple_of(32) {
                    observe_stream_state(
                        stream,
                        StreamState::Streaming,
                        StreamState::Paused,
                        &status,
                    );
                    observe_stream_state(
                        stream,
                        StreamState::Paused,
                        StreamState::Streaming,
                        &status,
                    );
                } else {
                    match (w + (iter % 8) as usize) % 8 {
                        0 => status.mark_running(),
                        1 => status.mark_degraded("simulated SPA contract violation"),
                        2 => status.begin_reconnect(1, 3, Duration::from_millis(1)),
                        3 => status.mark_failed(stream, "simulated daemon restart"),
                        4 => {
                            let _ = status.state();
                        }
                        5 => {
                            let _ = status.failure();
                        }
                        6 => status.mark_running(),
                        _ => status.mark_failed(stream, "simulated stream error"),
                    }
                }
                iter += 1;
                if iter.is_multiple_of(64) {
                    std::thread::sleep(Duration::from_micros(20));
                }
            }
        }));
    }

    // 4 rate workers: publisher + constructor roles following the production
    // rate-renegotiation protocol. The causal chain is:
    //
    //   1. `publish_host_rate(rate)`   — publisher role: publish the desired rate.
    //   2. `sync_rate` (RT callback)   — detects the discrepancy, bumps
    //      `requested_rate_generation` and arms
    //      `RT_STATUS_NEEDS_RESAMPLER_REBUILD`.
    //   3. `request_resampler_swap`    — constructor role: dispatched *only*
    //      after the RT observed the publish, capturing the updated generation
    //      under the harness lock (the same "photograph"
    //      `handle_resampler_rebuild` takes before building).
    //   4. `drain_resamplers` (RT)     — installs the envelope, clears
    //      `RT_STATUS_RESAMP_SWAP_PENDING` and the callback processes DSP.
    //
    // Dispatching the swap *before* the RT observes the publish is the Phase-5
    // starvation bug: the envelope carries a stale generation, is discarded by
    // `drain_resamplers` without unmuting, and `RESAMP_SWAP_PENDING` stays
    // armed — the fail-closed rollback guard skips every callback and
    // `frame_count` never advances. The publishing window bounds the publisher
    // role so rate workers spend the final second exclusively in the constructor
    // role; the constructor role keeps polling until `stop`, so the final
    // published rate always receives its envelope (both loops
    // yield/sleep so the RT driver wins the harness lock).
    for w in 0..4 {
        let harness = Arc::clone(&harness);
        let rt_status = Arc::clone(&rt_status_flags);
        let stop = Arc::clone(&stop);
        let swaps_requested = Arc::clone(&swaps_requested);
        let rt_callbacks_done = Arc::clone(&rt_callbacks_done);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            while rt_callbacks_done.load(Ordering::Acquire) == 0 && !stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_micros(WORKER_YIELD_US));
            }
            let start = Instant::now();
            let mut next_publish = start + Duration::from_millis(6 * w as u64);
            let mut publish_step = 0usize;
            let mut iter = 0u64;
            let mut last_delivered_gen = 0u64;
            while !stop.load(Ordering::Acquire) {
                // Publisher role (bounded by window): publish the desired host
                // rate with staggered intervals across workers, and release
                // the lock immediately — the RT callback observes the publish
                // in its own `sync_rate` run.
                let now = Instant::now();
                if now.duration_since(start) < RATE_PUBLISH_WINDOW && now >= next_publish {
                    let rate = VALID_RATES[(w + publish_step) % VALID_RATES.len()];
                    let mut h = harness.lock().expect("harness lock");
                    h.publish_host_rate(rate);
                    publish_step += 1;
                    next_publish = now + RATE_PUBLISH_INTERVAL;
                }
                // Constructor role: only when the RT observed a request for a
                // generation this worker has not delivered yet (lock-free fast
                // path — zero mutex contention while the callback is unmuted).
                let req_gen = rt_status.requested_rate_generation.load(Ordering::Acquire);
                if req_gen != last_delivered_gen
                    && rt_status.check_flag_acquire(RT_STATUS_NEEDS_RESAMPLER_REBUILD)
                {
                    let mut h = harness.lock().expect("harness lock");
                    // Re-verify under the lock (atomic vs the RT callback) and
                    // capture the updated generation + requested rates — the
                    // production `handle_resampler_rebuild` photograph. The
                    // envelope is stamped with `requested_rate_generation`,
                    // which cannot advance while the lock is held.
                    let req_gen = h
                        .rt_status()
                        .requested_rate_generation
                        .load(Ordering::Acquire);
                    let host = h.rt_status().requested_host_rate.load(Ordering::Relaxed);
                    let nam = h.rt_status().requested_nam_rate.load(Ordering::Relaxed);
                    if req_gen != last_delivered_gen
                        && host != 0
                        && nam != 0
                        && h.request_resampler_swap(host, nam).is_ok()
                    {
                        last_delivered_gen = req_gen;
                        swaps_requested.fetch_add(1, Ordering::Relaxed);
                    }
                }
                iter += 1;
                // Calibrated micro-yield: the RT driver always wins a
                // scheduling slot even on a saturated host.
                if iter.is_multiple_of(16) {
                    std::thread::sleep(Duration::from_micros(WORKER_YIELD_US));
                } else {
                    std::thread::yield_now();
                }
            }
        }));
    }

    // 2 shutdown workers: toggle the cooperative SHUTDOWN trigger. A short
    // sleep per toggle keeps the loop from hogging every CPU.
    for _ in 0..2 {
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut on = false;
            while !stop.load(Ordering::Acquire) {
                on = !on;
                SHUTDOWN.store(on, Ordering::Release);
                std::thread::sleep(Duration::from_micros(20));
            }
        }));
    }

    // 1 control loop: polls the status machine like run.rs — on failure it
    // enters the bounded reconnect cycle, on SHUTDOWN it exits cooperatively.
    {
        let status = Arc::clone(&status);
        let stop = Arc::clone(&stop);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut reconnect_attempt = 0u32;
            while !stop.load(Ordering::Acquire) {
                if SHUTDOWN.load(Ordering::Acquire) {
                    break;
                }
                if status.is_failed() {
                    reconnect_attempt = reconnect_attempt.wrapping_add(1);
                    status.begin_reconnect(reconnect_attempt, 3, Duration::from_millis(1));
                }
                std::thread::sleep(Duration::from_micros(20));
            }
        }));
    }

    // 1 RT driver: continuous audio callbacks, verifying the sample-rate read
    // invariant after every callback (no inconsistent rate reads).
    {
        let harness = Arc::clone(&harness);
        let stop = Arc::clone(&stop);
        let rt_callbacks_done = Arc::clone(&rt_callbacks_done);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut iter = 0u64;
            while !stop.load(Ordering::Acquire) {
                {
                    let mut h = harness.lock().expect("harness lock");
                    let mut in_l = [0f32; BLOCK];
                    let mut in_r = [0f32; BLOCK];
                    h.run_callback(&mut in_l, &mut in_r, BLOCK);
                    let rate = h.current_host_rate();
                    assert!(
                        VALID_RATES.contains(&rate),
                        "inconsistent sample-rate read: applied {rate} Hz is not a published rate"
                    );
                    if iter.is_multiple_of(32) {
                        h.consume_gc();
                    }
                }
                rt_callbacks_done.fetch_add(1, Ordering::Release);
                iter += 1;
                if iter.is_multiple_of(64) {
                    std::thread::yield_now();
                }
            }
        }));
    }

    assert_eq!(handles.len(), MODEL_CHECK_THREADS, "worker mix drift");

    barrier.wait();
    std::thread::sleep(STRESS_WINDOW);
    // Ensure slow instrumented runs (e.g. TSan) observe at least one RT
    // callback and one resampler swap before requesting cooperative stop.
    let progress_deadline = Instant::now() + MIN_PROGRESS_TIMEOUT;
    while (rt_callbacks_done.load(Ordering::Acquire) == 0
        || swaps_requested.load(Ordering::Acquire) == 0)
        && Instant::now() < progress_deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    stop.store(true, Ordering::Release);
    for th in handles {
        th.join().expect("model-check thread panicked");
    }
    watcher.join().expect("watcher panicked");

    assert!(
        !violation.load(Ordering::Acquire),
        "model-check invariant violation: {}",
        *violation_msg.lock().expect("violation msg lock")
    );

    let snap = status.snapshot();
    assert!(
        snap.invariants_hold(),
        "final status snapshot incoherent: {snap:?}"
    );
    let callbacks = harness.lock().expect("harness lock").frame_count();
    assert!(callbacks > 0, "RT driver never processed a callback");
    let swaps = swaps_requested.load(Ordering::Relaxed);
    assert!(
        swaps > 0,
        "rate-renegotiation workers never pushed a resampler swap request — test is vacuous"
    );
    // The marker names the harness metric honestly — DSP
    // quantums processed, never "audio callbacks" (the harness throughput is
    // state-machine throughput, not RT audio throughput).
    eprintln!(
        "TEST_RESULT[concurrency_stress]=PASS profile=release+testing threads={MODEL_CHECK_THREADS} window_ms={} dsp_quantums={callbacks} swaps_requested={swaps}",
        STRESS_WINDOW.as_millis(),
    );
}

// ── 3b. State-machine throughput ───────────────────────────────────────────

/// DSP quantums for the SPSC throughput gate.
const THROUGHPUT_QUANTUMS: usize = 20_000;

/// Upper bound on pushes the producer thread attempts.
const THROUGHPUT_MAX_PUSHES: u64 = 60_000;

/// Hard bound on the command backlog any single callback may leave behind.
/// Each SPSC ring holds `SPSC_CAPACITY` (64) payloads; with 5 channels plus 5
/// deferred slots plus the parking-lot latch, the worst structural backlog is
/// 64×5 + 6 = 326 — the per-callback drain budgets (16 scalar + 8
/// structural pops) keep the backlog inside the channel capacity, never
/// unbounded.
const MAX_BACKLOG_PER_QUANTUM: usize = 64 * 5 + 6;

/// Production-SPSC state-machine throughput.
///
/// Unlike the 16-thread interleaving stress above, this gate measures
/// *throughput* — and only through the production protocol. The harness is
/// split into its two production faces ([`RtSwapHarness::into_parts`]): a
/// single-writer producer thread pushes swap commands through the real bounded
/// ring buffers (exactly the production main-thread face) while the RT side
/// runs continuous DSP quantums. There is **no global mutex** on the measured
/// path. Accounting:
///
/// - producer face: `attempted` / `enqueued` / `dropped` (every push counted);
/// - RT face, per callback: `structural_applied`, `param_pops`,
///   `structural_pops`, `commands_remaining`;
/// - RT face, cumulative: `swaps_superseded`, `swaps_deferred` (coalescing
///   telemetry from `RtStatusFlags`).
///
/// The receipt marker names the metric honestly (`dsp_quantums`, `swaps_*`),
/// never "audio callbacks" — harness throughput is state-machine throughput,
/// not RT audio throughput.
#[test]
#[ignore = "Concurrency SPSC throughput: production-SPSC swap accounting without a global mutex — long suite only (tests-long.sh Phase 5)"]
fn concurrent_spsc_throughput_swap_accounting() {
    let _shutdown = common::ShutdownGuard::new();

    let mut h = RtSwapHarness::new(SAMPLE_RATE, SAMPLE_RATE).expect("throughput harness");
    h.push_load_model(Some(linear_a()), Some(linear_b()), 1.0, 1.0, SAMPLE_RATE);
    for _ in 0..8 {
        let mut l = [0f32; BLOCK];
        let mut r = [0f32; BLOCK];
        h.run_callback(&mut l, &mut r, BLOCK);
    }
    h.consume_gc();

    // Split into the two production faces: no mutex between producer and RT.
    let (mut producer, mut rt) = h.into_parts();

    let stop = Arc::new(AtomicBool::new(false));
    let producer_handle = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut iter = 0u64;
            while iter < THROUGHPUT_MAX_PUSHES && !stop.load(Ordering::Acquire) {
                match iter % 5 {
                    0 => {
                        producer.push_load_model(
                            Some(linear_a()),
                            Some(linear_b()),
                            1.0,
                            1.0,
                            SAMPLE_RATE,
                        );
                    }
                    1 => producer.push_slimmable(iter, 2, linear_a(), Some(linear_b())),
                    2 => producer.push_cabsim(Some(cabsim_pair())),
                    3 => {
                        producer.push_input_gain(0.5 + 0.01 * (iter % 100) as f32);
                        producer.push_output_gain(1.0);
                    }
                    _ => producer.push_os_pair(
                        neural_amp_modeler_rs::dsp::oversample::OversampleEngine::new(
                            neural_amp_modeler_rs::dsp::oversample::OversampleFactor::X2,
                            BLOCK * 2,
                        )
                        .expect("OS engine"),
                        neural_amp_modeler_rs::dsp::oversample::OversampleEngine::new(
                            neural_amp_modeler_rs::dsp::oversample::OversampleFactor::X2,
                            BLOCK * 2,
                        )
                        .expect("OS engine"),
                    ),
                }
                iter += 1;
                if iter.is_multiple_of(16) {
                    std::thread::yield_now();
                }
            }
            producer
        })
    };

    let (sig_l, sig_r) = test_signal_blocks(THROUGHPUT_QUANTUMS);
    let mut in_l = [0f32; BLOCK];
    let mut in_r = [0f32; BLOCK];
    let mut total_applied = 0u64;
    let mut total_param_pops = 0u64;
    let mut total_structural_pops = 0u64;
    let mut max_backlog = 0usize;
    let mut busy_quantums = 0u64;

    for block in 0..THROUGHPUT_QUANTUMS {
        in_l.copy_from_slice(&sig_l[block * BLOCK..(block + 1) * BLOCK]);
        in_r.copy_from_slice(&sig_r[block * BLOCK..(block + 1) * BLOCK]);
        let acc = rt.run_callback_accounted(&mut in_l, &mut in_r, BLOCK);
        total_applied += acc.structural_applied as u64;
        total_param_pops += acc.param_pops as u64;
        total_structural_pops += acc.structural_pops as u64;
        max_backlog = max_backlog.max(acc.commands_remaining);
        if acc.structural_applied > 0 || acc.param_pops > 0 || acc.structural_pops > 0 {
            busy_quantums += 1;
        }
        if block.is_multiple_of(64) {
            rt.consume_gc();
        }
    }

    // Stop the producer and absorb whatever it enqueued before noticing.
    stop.store(true, Ordering::Release);
    let producer = producer_handle.join().expect("producer thread panicked");
    let mut drained = 0usize;
    while rt.commands_pending() && drained < 8192 {
        let acc = rt.run_callback_accounted(&mut in_l, &mut in_r, BLOCK);
        total_applied += acc.structural_applied as u64;
        total_param_pops += acc.param_pops as u64;
        total_structural_pops += acc.structural_pops as u64;
        max_backlog = max_backlog.max(acc.commands_remaining);
        if acc.structural_applied > 0 || acc.param_pops > 0 || acc.structural_pops > 0 {
            busy_quantums += 1;
        }
        rt.consume_gc();
        drained += 1;
    }
    let swaps_pending = rt.commands_pending_count();

    let attempted = producer.attempted();
    let enqueued = producer.enqueued();
    let dropped = producer.dropped();
    let superseded = rt
        .rt_status()
        .structural_superseded_total
        .load(Ordering::Relaxed);
    let deferred = rt
        .rt_status()
        .structural_deferred_total
        .load(Ordering::Relaxed);
    let dsp_quantums = rt.frame_count();

    // Complete swap accounting: every attempt either
    // entered a ring or was dropped by the bounded channel.
    assert_eq!(
        attempted,
        enqueued + dropped,
        "producer accounting must balance: attempted={attempted} enqueued={enqueued} dropped={dropped}"
    );
    assert!(
        enqueued > 0,
        "no command reached the SPSC rings — vacuous throughput"
    );
    assert!(
        total_applied > 0,
        "no structural swap was ever applied — vacuous throughput"
    );
    assert!(
        dsp_quantums > 0,
        "no DSP quantum executed — vacuous throughput"
    );
    assert!(
        busy_quantums > 0,
        "per-callback accounting recorded no quantum with drained work"
    );
    assert!(
        max_backlog <= MAX_BACKLOG_PER_QUANTUM,
        "command backlog {max_backlog} exceeds the channel-capacity bound \
         {MAX_BACKLOG_PER_QUANTUM} (5 SPSC rings × 64 + deferred + parking)"
    );
    assert!(
        swaps_pending == 0,
        "complete swap accounting requires full absorption after the drain: \
         {swaps_pending} commands still queued/parked"
    );

    eprintln!(
        "TEST_RESULT[spsc_throughput]=PASS profile=release+testing dsp_quantums={dsp_quantums} \
         swaps_attempted={attempted} swaps_enqueued={enqueued} swaps_dropped={dropped} \
         swaps_applied={total_applied} swaps_superseded={superseded} swaps_deferred={deferred} \
         swaps_pending={swaps_pending} param_pops={total_param_pops} \
         structural_pops={total_structural_pops} busy_quantums={busy_quantums} \
         max_backlog={max_backlog} spsc=production mutex=none"
    );
}

/// Exercises a coupled `1→2` planar WaveNet and a distinct stereo WAV IR pair
/// through the production `RtSwapHarness`, asserting finite stereo output and
/// independent L/R IR responses.
#[test]
#[ignore = "RT coverage cell: coupled 1x2 planar model and distinct stereo WAV IR — long suite"]
fn rt_cell_coupled_1x2_and_stereo_ir_finite() {
    use neural_amp_modeler_rs::common::diagnostics::SystemSnapshot;
    use neural_amp_modeler_rs::loader::{ChannelMode, ModelLoader};

    let mut weights = Vec::new();
    let channels = 2usize;
    let kernel_size = 2usize;
    weights.resize(weights.len() + channels, 0.25_f32); // rechannel 2x1
    weights.resize(weights.len() + channels * channels * kernel_size, 0.1_f32); // conv
    weights.resize(weights.len() + channels, 0.0_f32); // conv bias
    weights.resize(weights.len() + channels, 0.2_f32); // input_mixin 2x1
    weights.resize(weights.len() + channels * channels, 0.1_f32); // 1x1
    weights.resize(weights.len() + channels, 0.0_f32); // 1x1 bias
    weights.extend_from_slice(&[0.5_f32, 0.1, -0.1, 0.6, 0.0, 0.0]); // head_rechannel 2x2 + bias
    weights.push(0.8_f32); // head_scale
    let json = serde_json::json!({
        "version": "0.5.4",
        "architecture": "WaveNet",
        "metadata": {},
        "config": {
            "layers": [{
                "input_size": 1,
                "condition_size": 1,
                "head_size": 2,
                "channels": channels,
                "kernel_size": kernel_size,
                "dilations": [1],
                "activation": "Tanh",
                "gated": false,
                "head_bias": true
            }]
        },
        "weights": weights,
        "sample_rate": SAMPLE_RATE
    });
    let dir = std::env::temp_dir().join("nam_pipe_rt_cell_1x2");
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let model_path = dir.join("coupled_1x2.nam");
    std::fs::write(&model_path, serde_json::to_vec(&json).expect("serialize")).expect("write");

    let pair = ModelLoader::from_path(&model_path)
        .channel_mode(ChannelMode::DualMono)
        .load(&SystemSnapshot::capture())
        .expect("coupled 1x2 WaveNet must load");
    let _ = std::fs::remove_file(&model_path);

    let mut h = RtSwapHarness::new(SAMPLE_RATE, SAMPLE_RATE).expect("harness");
    h.push_load_model(
        pair.model_l,
        pair.model_r,
        pair.input_mult_adj,
        pair.output_mult_adj,
        pair.sample_rate,
    );
    h.push_cabsim(Some(cabsim_pair()));
    h.push_input_gain(1.0);
    h.push_output_gain(1.0);

    let mut l_energy = 0.0_f64;
    let mut r_energy = 0.0_f64;
    let mut diff_energy = 0.0_f64;
    // `cabsim_pair()` uses `PARTITION = 512` (`8 * BLOCK`), and `CabSimAdapter`
    // primes its output queue with one partition of silence for constant latency.
    // Run 16 blocks so the post-latency signal emerges cleanly.
    for block in 0..16 {
        let mut in_l = [0.0_f32; BLOCK];
        let mut in_r = [0.0_f32; BLOCK];
        for i in 0..BLOCK {
            let s = 0.25 * ((block * BLOCK + i) as f32 * 0.1).sin();
            in_l[i] = s;
            in_r[i] = s;
        }
        let n = h.run_callback(&mut in_l, &mut in_r, BLOCK);
        for (&ol, &or) in h.out_l()[..n].iter().zip(&h.out_r()[..n]) {
            assert!(ol.is_finite() && or.is_finite(), "non-finite stereo output");
            l_energy += f64::from(ol) * f64::from(ol);
            r_energy += f64::from(or) * f64::from(or);
            let d = f64::from(ol - or);
            diff_energy += d * d;
        }
    }
    h.consume_gc();
    assert!(
        l_energy > 0.0 && r_energy > 0.0,
        "expected non-silent output"
    );
    assert!(
        diff_energy > 0.0,
        "distinct coupled 1x2 + stereo IR must produce distinct L/R channels"
    );
}
