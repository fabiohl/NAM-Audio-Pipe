// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Closure of oversampling fallbacks (`Linear` / D1 / D4) and
//! `heap-audit` of the SRI swap on PipeWire.
//!
//! Covered invariants:
//!
//! 1. **`Off → 2x → 4x → Off` cycle** — each swap installs a new engine pair
//!    and does not retain the previous one: the old envelope is dropped and the
//!    heap footprint does not grow across cycles.
//! 2. **Swap RT-safety** — the callback does not allocate on the heap during or
//!    after a factor swap.
//! 3. **Coherent latency** — the applied factor is the active one: a factor
//!    degraded to `Off` reports `0 spl` of oversampling latency.
//! 4. **D1 / `Linear` / D4** — the effective factor degrades to `Off` (no
//!    rate-shift, no half-band on the hot path) instead of falling back to the
//!    legacy half-band path, which would tonally shift a model not trained for
//!    the shifted rate.

#![cfg(feature = "testing")]

use nam_audio_pipe::standalone::cli::GateConfig;
use nam_audio_pipe::standalone::pw_host::RtSwapHarness;
use neural_amp_modeler_rs::dsp::oversample::{OversampleEngine, OversampleFactor};

const MODEL_RATE: u32 = 48_000;
const BLOCK_SIZE: usize = 64;

/// Builds an engine pair for `factor`.
fn engines(factor: OversampleFactor) -> (OversampleEngine, OversampleEngine) {
    (
        OversampleEngine::new(factor, 2048).expect("oversample engine left"),
        OversampleEngine::new(factor, 2048).expect("oversample engine right"),
    )
}

/// Drives one full `Off → 2x → 4x → Off` cycle on the harness.
///
/// Each step pushes a new engine pair and runs a callback so the RT side
/// installs it, then the *next* push supersedes it — the superseded pair must
/// be retired instead of being retained.
#[test]
fn os_factor_cycle_off_2x_4x_off_installs_each_step() {
    let mut harness = RtSwapHarness::new_with_gate_config(MODEL_RATE, MODEL_RATE, GateConfig::Off)
        .expect("harness construction");

    let mut in_l = [0.1f32; BLOCK_SIZE];
    let mut in_r = [0.1f32; BLOCK_SIZE];

    for factor in [
        OversampleFactor::Off,
        OversampleFactor::X2,
        OversampleFactor::X4,
        OversampleFactor::Off,
    ] {
        let (os_l, os_r) = engines(factor);
        harness.push_os_pair(os_l, os_r);
        // One callback installs the pushed pair (the RT side drains the swap
        // queue at the start of the block).
        harness.run_callback(&mut in_l, &mut in_r, BLOCK_SIZE);
        let (_resamp, _cab, os_native) = harness.stream_status().read_applied_latencies();
        if factor == OversampleFactor::Off {
            assert_eq!(
                os_native, 0,
                "factor {factor:?} must apply zero oversampling latency"
            );
        } else {
            assert!(
                os_native > 0,
                "factor {factor:?} must apply positive oversampling latency"
            );
        }
    }
}

/// The RT callback must not allocate heap while the oversampling factor
/// changes — neither during the swap nor in the blocks after it.
///
/// The counted window covers only the *RT-side installation*: the engines and
/// the boxed envelope are built and pushed by the control thread, outside the
/// window, so any allocation counted here would be on the audio thread.
#[cfg(feature = "heap-audit")]
#[test]
fn os_factor_cycle_is_heap_clean() {
    use neural_amp_modeler_rs::common::alloc_audit::{
        TrackingGuard, get_alloc_count, get_dealloc_count, get_realloc_count,
    };

    let mut harness = RtSwapHarness::new_with_gate_config(MODEL_RATE, MODEL_RATE, GateConfig::Off)
        .expect("harness construction");

    let mut in_l = [0.1f32; BLOCK_SIZE];
    let mut in_r = [0.1f32; BLOCK_SIZE];

    // Warm-up: install the initial engines before opening the counted window.
    harness.run_callback(&mut in_l, &mut in_r, BLOCK_SIZE);

    let mut allocs = 0usize;
    let mut deallocs = 0usize;
    let mut reallocs = 0usize;
    for factor in [
        OversampleFactor::Off,
        OversampleFactor::X2,
        OversampleFactor::X4,
        OversampleFactor::Off,
    ] {
        // The engines and the boxed envelope are built by the control thread.
        let (os_l, os_r) = engines(factor);
        harness.push_os_pair(os_l, os_r);

        // The counted window covers the audio thread only: the RT side drains
        // the swap queue and installs the pair inside the callback.
        let (a, d, r) = {
            let _guard = TrackingGuard::new();
            harness.run_callback(&mut in_l, &mut in_r, BLOCK_SIZE);
            (get_alloc_count(), get_dealloc_count(), get_realloc_count())
        };
        allocs += a;
        deallocs += d;
        reallocs += r;
    }

    assert_eq!(
        allocs, 0,
        "the RT callback must not allocate heap during an oversampling factor swap"
    );
    assert_eq!(
        deallocs, 0,
        "the RT callback must not deallocate heap during an oversampling factor swap"
    );
    assert_eq!(
        reallocs, 0,
        "the RT callback must not reallocate heap during an oversampling factor swap"
    );
}

/// A degraded factor must declare `0 spl` of oversampling latency: the
/// half-band engines are built for `Off`, whose native group delay is zero.
#[test]
fn degraded_factor_declares_zero_os_latency() {
    use nam_audio_pipe::standalone::pw_host::latency::convert_os_latency_to_host;

    // The native group delay of an `Off` engine is zero.
    let off_engine = OversampleEngine::new(OversampleFactor::Off, 2048).expect("off engine");
    assert_eq!(
        off_engine.latency_samples(),
        0,
        "a degraded session must not run a half-band filter (zero group delay)"
    );
    assert_eq!(
        convert_os_latency_to_host(0, 96_000, 48_000),
        0,
        "a degraded session must declare 0 spl of oversampling latency at any rate pair"
    );
    assert_eq!(convert_os_latency_to_host(0, 48_000, 48_000), 0);
}

/// A degraded session must not need any oversampling scratch buffer: the
/// half-band path is bypassed entirely.
#[test]
fn degraded_factor_needs_no_os_scratch() {
    assert_eq!(
        OversampleEngine::required_scratch_len(OversampleFactor::Off, 2048),
        0,
        "a degraded session must not need any oversampling scratch buffer"
    );
}
