// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Cycle-timing, summary statistics, and best-effort thread pinning helpers
//! shared by A/B benchmark binaries.

use crate::standalone::rt_setup::{PinThreadError, pin_current_thread};
use neural_amp_modeler_rs::models::StaticModel;
use std::time::{Duration, Instant};

/// Effective native sample rate of a built model, matching the Core loader:
/// a Sequential chain without its own rate reports its resolved child rate
/// (or the 48 kHz engine default), not only the root JSON `sample_rate` field.
pub fn effective_model_sample_rate(model: &StaticModel, root_declared: Option<f32>) -> u32 {
    match model {
        StaticModel::Sequential(chain) => chain.expected_sample_rate() as u32,
        _ => root_declared.unwrap_or(48_000.0) as u32,
    }
}

/// Summary distribution (exact min/max, mean, nearest-rank percentiles) of
/// per-operation cycle or nanosecond samples.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Stats {
    /// Number of recorded samples.
    pub n: usize,
    /// Minimum observed value.
    pub min: u64,
    /// Arithmetic mean of all observed values.
    pub mean: f64,
    /// 50th percentile (median), nearest-rank.
    pub p50: u64,
    /// 99th percentile, nearest-rank.
    pub p99: u64,
    /// 99.9th percentile, nearest-rank.
    pub p999: u64,
    /// Maximum observed value.
    pub max: u64,
}

impl Stats {
    /// Computes summary statistics over `samples` (returns `Default` when empty).
    pub fn of(mut samples: Vec<u64>) -> Self {
        let n = samples.len();
        if n == 0 {
            return Self::default();
        }
        samples.sort_unstable();
        let idx = |p: f64| {
            let i = ((n as f64) * p).ceil() as usize;
            samples[i.min(n).saturating_sub(1)]
        };
        let sum: u128 = samples.iter().map(|&c| c as u128).sum();
        Self {
            n,
            min: samples[0],
            mean: sum as f64 / n as f64,
            p50: idx(0.50),
            p99: idx(0.99),
            p999: idx(0.999),
            max: *samples.last().expect("n > 0"),
        }
    }
}

/// Serialized TSC timestamp in cycles (`lfence; rdtsc` on `x86_64`, `0` elsewhere).
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub fn rdtsc_cycles() -> u64 {
    // SAFETY: `_mm_lfence` + `_rdtsc` are available on all x86-64 CPUs; they
    // perform no memory access and have no side effects beyond reading TSC.
    unsafe {
        core::arch::x86_64::_mm_lfence();
        core::arch::x86_64::_rdtsc()
    }
}

/// Serialized virtual counter timestamp on `aarch64` (`isb; mrs cntvct_el0`).
#[cfg(target_arch = "aarch64")]
#[inline(always)]
pub fn rdtsc_cycles() -> u64 {
    let val: u64;
    // SAFETY: `isb` + reading `cntvct_el0` is unprivileged on Linux aarch64
    // (EL0 access enabled by the kernel), performs no memory access, and has no
    // side effects beyond reading the monotonic virtual timer counter.
    unsafe {
        core::arch::asm!(
            "isb",
            "mrs {val}, cntvct_el0",
            val = out(reg) val,
            options(nomem, nostack, preserves_flags),
        );
    }
    val
}

/// Reads the architectural counter frequency in Hz on `aarch64` (`cntfrq_el0`).
#[cfg(target_arch = "aarch64")]
#[inline(always)]
pub fn cntfrq_hz() -> u64 {
    let freq: u64;
    // SAFETY: `cntfrq_el0` is a read-only architectural register exposed at EL0
    // on Linux aarch64; no memory access or side effects.
    unsafe {
        core::arch::asm!(
            "mrs {freq}, cntfrq_el0",
            freq = out(reg) freq,
            options(nomem, nostack, preserves_flags),
        );
    }
    freq
}

/// Serialized TSC timestamp in cycles (`0` on unsupported architectures).
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
#[inline(always)]
pub fn rdtsc_cycles() -> u64 {
    0
}

/// Returns the counter clock frequency in Hz.
///
/// On `aarch64`, reads `cntfrq_el0` directly without truncating to 1 MHz.
/// On other architectures, calibrates via [`measure_freq_ghz_x1000`].
#[cfg(target_arch = "aarch64")]
pub fn counter_freq_hz() -> u64 {
    cntfrq_hz()
}

/// Returns the counter clock frequency in Hz.
///
/// On non-`aarch64` targets, derives Hz from [`measure_freq_ghz_x1000`].
#[cfg(not(target_arch = "aarch64"))]
pub fn counter_freq_hz() -> u64 {
    measure_freq_ghz_x1000().saturating_mul(1_000_000)
}

/// Converts raw counter cycles to integer nanoseconds using exact `u128` Hz
/// arithmetic. Returns `0` when `freq_hz == 0`.
#[inline]
pub fn cycles_to_ns(cycles: u64, freq_hz: u64) -> u64 {
    if freq_hz == 0 {
        return 0;
    }
    ((u128::from(cycles) * 1_000_000_000) / u128::from(freq_hz)) as u64
}

/// Converts a mean cycle count to nanoseconds using exact Hz scaling.
/// Returns `0.0` when `freq_hz == 0`.
#[inline]
pub fn cycles_to_ns_f64(cycles: f64, freq_hz: u64) -> f64 {
    if freq_hz == 0 {
        return 0.0;
    }
    cycles * 1_000_000_000.0 / freq_hz as f64
}

/// Measures the effective counter frequency in GHz × 1000.
#[cfg(target_arch = "aarch64")]
pub fn measure_freq_ghz_x1000() -> u64 {
    let hz = cntfrq_hz();
    if hz > 0 {
        return hz / 1_000_000;
    }
    let _ = rdtsc_cycles();
    std::thread::sleep(Duration::from_millis(5));
    let t0 = rdtsc_cycles();
    let wall = Instant::now();
    std::thread::sleep(Duration::from_millis(120));
    let t1 = rdtsc_cycles();
    let ns = wall.elapsed().as_nanos().max(1) as u64;
    let cyc = t1.saturating_sub(t0);
    (cyc * 1000) / ns
}

/// Measures the effective TSC frequency in GHz × 1000 over a ~120 ms window.
#[cfg(not(target_arch = "aarch64"))]
pub fn measure_freq_ghz_x1000() -> u64 {
    let _ = rdtsc_cycles();
    std::thread::sleep(Duration::from_millis(5));
    let t0 = rdtsc_cycles();
    let wall = Instant::now();
    std::thread::sleep(Duration::from_millis(120));
    let t1 = rdtsc_cycles();
    let ns = wall.elapsed().as_nanos().max(1) as u64;
    let cyc = t1.saturating_sub(t0);
    (cyc * 1000) / ns
}

/// Pins the calling thread to `cpu` best-effort: syscall failures warn and
/// continue, whereas out-of-bounds CPUs fail closed with [`PinThreadError`].
pub fn pin_thread(cpu: Option<usize>) -> Result<(), PinThreadError> {
    match pin_current_thread(cpu) {
        Ok(()) => Ok(()),
        Err(PinThreadError::SyscallFailed { cpu, .. }) => {
            eprintln!("  warn: could not pin thread to cpu {cpu}");
            Ok(())
        }
        Err(e @ PinThreadError::CpuOutOfBounds { .. }) => Err(e),
        Err(e) => {
            eprintln!("  warn: could not pin thread: {e}");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_to_ns_handles_exact_arm_frequencies_and_zero() {
        // 19.2 MHz (common ARM64 virtual timer): 19_200 cycles == 1 ms (1_000_000 ns)
        assert_eq!(cycles_to_ns(19_200, 19_200_000), 1_000_000);
        // 62.5 MHz (common ARM64 server timer): 62_500 cycles == 1 ms (1_000_000 ns)
        assert_eq!(cycles_to_ns(62_500, 62_500_000), 1_000_000);
        // Zero frequency never divides by zero.
        assert_eq!(cycles_to_ns(19_200, 0), 0);
        assert_eq!(cycles_to_ns_f64(19_200.0, 0), 0.0);
        assert!((cycles_to_ns_f64(19_200.0, 19_200_000) - 1_000_000.0).abs() < 1e-6);
    }
}
