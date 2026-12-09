// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
#![cfg(all(feature = "dual-mono", feature = "testing"))]

//! Absolute latency of the complete NAM-Audio-Pipe chain (`RtSwapHarness`:
//! input gain → resampler → model → resampler → output gain) against the
//! engine's f64 reference oracle.
//!
//! The Pipe-internal fidelity harnesses search for the best integer shift before
//! measuring ESR. This test removes that freedom: an impulse is driven after a
//! settling warmup (so the gain/DC smoothers reach their targets, as in the
//! production stream), the oracle is evaluated on the identical host-rate
//! signal, and the production output is compared at shift `0` only. Shifts
//! `±1..=3` are measured as sensitivity controls and must stay far above the
//! gate, so a one-sample delay change inside the old search window is detected.

use nam_audio_pipe::standalone::cli::GateConfig;
use nam_audio_pipe::standalone::pw_host::RtSwapHarness;
use neural_amp_modeler_rs::common::diagnostics::SystemSnapshot;
use neural_amp_modeler_rs::dsp::resampler::NamResampler;
use neural_amp_modeler_rs::loader::nam_json::{NamModelData, parse_nam_json};
use neural_amp_modeler_rs::loader::{LoadOptions, load_and_build_model};
use neural_amp_modeler_rs::testing::perceptual::compute_esr;
use neural_amp_modeler_rs::testing::reference_oracle::{PrecisionConfig, oracle_forward};
use std::fs;
use std::path::{Path, PathBuf};

const MODEL_RATE: u32 = 48_000;
const WARMUP_48K: usize = 24_000;
const MEASURE: usize = 2_048;
const IMPULSE: f32 = 0.5;
const ZERO_SHIFT_ESR_GATE: f64 = 1.0e-6;
const SENSITIVITY_ESR_FLOOR: f64 = 1.0e-3;

const FIXTURES: [(&str, &str); 3] = [
    ("A1", "wavenet_a1_standard.nam"),
    ("A2", "a2_example.nam"),
    ("LSTM", "lstm.nam"),
];

/// `(host_rate, block)`: 48 kHz native (resampler bypass) with two quantum sizes,
/// and 44.1 kHz on the active resampler.
const CASES: [(u32, usize); 3] = [(48_000, 128), (48_000, 32), (44_100, 128)];

fn fixture_model(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/models")
        .join(name)
}

fn oracle_model_data(path: &Path) -> NamModelData {
    let json = fs::read_to_string(path).expect("read oracle fixture");
    let data = parse_nam_json(&json).expect("parse oracle fixture");
    if data.architecture == "SlimmableContainer" {
        let subs = data
            .config
            .submodels
            .as_ref()
            .expect("SlimmableContainer without submodels");
        let inner = subs
            .last()
            .and_then(|entry| entry.get("model"))
            .expect("submodel entry without `model`");
        serde_json::from_value(inner.clone()).expect("submodel does not parse as NamModelData")
    } else {
        data
    }
}

fn reference_resample(signal: &[f32], from_sr: u32, to_sr: u32) -> Vec<f32> {
    if from_sr == to_sr {
        return signal.to_vec();
    }
    let mut rs = NamResampler::new_simple(to_sr, from_sr)
        .unwrap_or_else(|e| panic!("reference_resample {from_sr} → {to_sr} failed: {e}"));
    let est = (signal.len() as f64 * to_sr as f64 / from_sr as f64).ceil() as usize + 512;
    let mut out_l = vec![0.0f32; est];
    let mut out_r = vec![0.0f32; est];
    let n = rs
        .process_output_mono(signal, &mut out_l, &mut out_r)
        .samples_written;
    out_l.truncate(n);
    out_l
}

fn shifted_esr(produced: &[f32], expected: &[f32], start: usize, shift: isize) -> f64 {
    let p = &produced[start..start + MEASURE];
    let e_start = start as isize + shift;
    let e = &expected[e_start as usize..e_start as usize + MEASURE];
    compute_esr(e, p)
}

fn run_case(label: &str, fixture: &str, host_rate: u32, block: usize) {
    let model_path = fixture_model(fixture);
    let pair = load_and_build_model(
        &model_path,
        &SystemSnapshot::capture(),
        true,
        LoadOptions::default(),
    )
    .unwrap_or_else(|e| panic!("{label}: load_and_build_model failed: {e}"));

    let warm = (WARMUP_48K as u64 * host_rate as u64 / MODEL_RATE as u64) as usize;
    let total = warm + MEASURE + 512;
    let mut host_input = vec![0.0f32; total];
    host_input[warm] = IMPULSE;

    let mut harness = RtSwapHarness::new_with_gate_config(host_rate, MODEL_RATE, GateConfig::Off)
        .unwrap_or_else(|e| panic!("{label}: harness construction failed: {e}"));
    harness.push_load_model(
        pair.model_l,
        pair.model_r,
        pair.input_mult_adj,
        pair.output_mult_adj,
        pair.sample_rate,
    );
    let mut produced: Vec<f32> = Vec::with_capacity(total + block);
    let mut offset = 0usize;
    while offset < total {
        let n = block.min(total - offset);
        let mut in_l = host_input[offset..offset + n].to_vec();
        let mut in_r = in_l.clone();
        let n_pw = harness.run_callback(&mut in_l, &mut in_r, n);
        produced.extend_from_slice(&harness.out_l()[..n_pw]);
        offset += n;
    }

    let oracle_input = reference_resample(&host_input, host_rate, MODEL_RATE);
    let oracle_in_f64: Vec<f64> = oracle_input
        .iter()
        .map(|&s| s as f64 * pair.input_mult_adj as f64)
        .collect();
    let oracle_out = oracle_forward(
        &oracle_model_data(&model_path),
        &oracle_in_f64,
        &PrecisionConfig::default(),
    );
    let oracle_scaled: Vec<f32> = oracle_out
        .iter()
        .map(|&s| (s * pair.output_mult_adj as f64) as f32)
        .collect();
    let expected = reference_resample(&oracle_scaled, MODEL_RATE, host_rate);

    let start = warm;
    assert!(
        produced.len() >= start + MEASURE && expected.len() >= start + MEASURE + 3,
        "{label}@{host_rate}/{block}: insufficient output (produced={}, expected={})",
        produced.len(),
        expected.len()
    );
    let esr0 = shifted_esr(&produced, &expected, start, 0);
    let mut worst_control = f64::INFINITY;
    for sh in [-3isize, -2, -1, 1, 2, 3] {
        let esr = shifted_esr(&produced, &expected, start, sh);
        println!("// Control: {label}@{host_rate}/{block} shift={sh:+} ESR={esr:.3e}");
        worst_control = worst_control.min(esr);
    }
    println!(
        "// Measured: {label}@{host_rate}Hz block={block} shift=0 ESR={esr0:.3e} (gate {ZERO_SHIFT_ESR_GATE:.0e}) window={MEASURE}"
    );
    assert!(
        esr0 < ZERO_SHIFT_ESR_GATE,
        "{label}@{host_rate}/{block}: zero-shift ESR {esr0:.3e} exceeds gate {ZERO_SHIFT_ESR_GATE:.0e}"
    );
    assert!(
        worst_control > SENSITIVITY_ESR_FLOOR,
        "{label}@{host_rate}/{block}: shifted control ESR {worst_control:.3e} below sensitivity floor {SENSITIVITY_ESR_FLOOR:.0e}"
    );
}

#[test]
fn chain_absolute_latency_is_zero_shift_against_oracle() {
    for (host_rate, block) in CASES {
        for (label, fixture) in FIXTURES {
            run_case(label, fixture, host_rate, block);
        }
    }
}
