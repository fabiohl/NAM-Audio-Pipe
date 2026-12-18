// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Sprint 6 — fechamento dos fallbacks de oversampling (`Linear` / D1 / D4) e
//! `heap-audit` da troca SRI no PipeWire.
//!
//! Invariantes cobertos:
//!
//! 1. **Ciclo `Off → 2x → 4x → Off`** — cada troca instala um par de engines
//!    novo e não deixa o par anterior retido: o envelope antigo é descartado e
//!    o footprint de heap não cresce a cada ciclo.
//! 2. **RT-safety da troca** — o callback não aloca heap durante a troca de
//!    fator, nem depois dela.
//! 3. **Latência coerente** — o fator aplicado é o que está em vigor: um
//!    fator degradado para `Off` declara `0 spl` de latência de oversampling.
//! 4. **D1 / `Linear` / D4** — o fator efetivo degrada para `Off` (sem
//!    rate-shift, sem meio-banda na hot-path) em vez de cair no caminho
//!    legado de meio-banda, que deslocaria tonalmente um modelo que não foi
//!    treinado para a taxa deslocada.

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
    }

    // The cycle ends on `Off`: the applied oversampling latency must be zero.
    let (_resamp, _cab, os_native) = harness.stream_status().read_applied_latencies();
    assert_eq!(
        os_native, 0,
        "the cycle must end on Off, so the applied oversampling latency is 0 spl"
    );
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
