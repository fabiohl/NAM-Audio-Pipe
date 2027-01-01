// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
#![cfg(feature = "testing")]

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

use nam_audio_pipe::standalone::cli::{GateConfig, GateMode};
use nam_audio_pipe::standalone::pw_host::RtSwapHarness;
use neural_amp_modeler_rs::common::diagnostics::SystemSnapshot;
use neural_amp_modeler_rs::dsp::cabsim::IrLevelPolicy;
use neural_amp_modeler_rs::dsp::cabsim::adapter::CabSimPair;
use neural_amp_modeler_rs::dsp::cabsim::loader::CabSimLoadedIr;
use neural_amp_modeler_rs::dsp::resampler::NamResampler;
use neural_amp_modeler_rs::loader::nam_json::{NamModelData, parse_nam_json};
use neural_amp_modeler_rs::loader::{ChannelMode, ModelLoader};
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
/// plus 44.1 kHz and 96 kHz on the active resampler.
// Measured (shift=0, window=2048, gate=1e-6; worst ±1 control >= 1.419e-2):
//   A1@96000/128: ESR=5.440e-12; A2@96000/128: ESR=1.073e-11; LSTM@96000/128: ESR=1.371e-9.
const CASES: [(u32, usize); 4] = [(48_000, 128), (48_000, 32), (44_100, 128), (96_000, 128)];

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
    let mut rs = NamResampler::new(to_sr, from_sr)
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
    let pair = ModelLoader::from_path(&model_path)
        .channel_mode(ChannelMode::DualMono)
        .load(&SystemSnapshot::capture())
        .unwrap_or_else(|e| panic!("{label}: model load failed: {e}"));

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

const PROD_HOST_RATE: u32 = 48_000;
const PROD_BLOCK: usize = 128;
const PROD_WARMUP: usize = 24_576;
const PROD_MEASURE: usize = 4_096;
const PROD_TOTAL: usize = PROD_WARMUP + PROD_MEASURE + 512;
const PROD_ESR_GATE: f64 = 1.0e-6;
const PROD_SENSITIVITY_FLOOR: f64 = 1.0e-3;
const REALTIME_DB_MULT: f32 = 0.8;
const INPUT_GAIN_STEP: f32 = 1.25;

fn production_fixture_model() -> PathBuf {
    fixture_model("lstm.nam")
}

fn production_cab_fixture() -> PathBuf {
    fixture_model("cabsim_ir_pgo.wav")
}

fn smooth_alpha(sample_rate: u32, cutoff_hz: f32) -> f64 {
    1.0 - (-(2.0 * std::f64::consts::PI * f64::from(cutoff_hz)) / f64::from(sample_rate)).exp()
}

struct RefSmoother {
    current: f64,
    target: f64,
    alpha: f64,
}

impl RefSmoother {
    fn new(initial: f32, sample_rate: u32, cutoff_hz: f32) -> Self {
        Self {
            current: f64::from(initial),
            target: f64::from(initial),
            alpha: smooth_alpha(sample_rate, cutoff_hz),
        }
    }

    fn set_target(&mut self, target: f32) {
        if target.is_finite() {
            self.target = f64::from(target);
        }
    }

    fn snap_to_target(&mut self) {
        self.current = self.target;
    }

    fn settled_at(&self, value: f64) -> bool {
        let tolerance = 1e-6_f64 * self.target.abs().max(1.0);
        (value - self.target).abs() <= tolerance
    }

    fn is_settled(&self) -> bool {
        self.settled_at(self.current)
    }

    fn tick(&mut self) -> f32 {
        if self.settled_at(self.current) {
            self.current = self.target;
        } else {
            let next = self.alpha * self.target + (1.0 - self.alpha) * self.current;
            if !next.is_finite() || next == self.current || self.settled_at(next) {
                self.current = self.target;
            } else {
                self.current = next;
                if self.current.abs() < 1e-15 {
                    self.current = 0.0;
                }
            }
        }
        self.current as f32
    }

    fn apply_block_stereo(&mut self, left: &mut [f32], right: &mut [f32]) {
        let len = left.len().min(right.len());
        if self.is_settled() {
            self.current = self.target;
            if (self.target - 1.0).abs() < 1e-7 {
                return;
            }
            let gain = self.target as f32;
            for i in 0..len {
                left[i] *= gain;
                right[i] *= gain;
            }
            return;
        }
        let mut index = 0usize;
        while index < len {
            if self.is_settled() {
                self.current = self.target;
                let gain = self.target as f32;
                if (self.target - 1.0).abs() >= 1e-7 {
                    for i in index..len {
                        left[i] *= gain;
                        right[i] *= gain;
                    }
                }
                return;
            }
            let next = self.alpha * self.target + (1.0 - self.alpha) * self.current;
            let gain = if !next.is_finite() || next == self.current || self.settled_at(next) {
                self.current = self.target;
                self.target as f32
            } else {
                self.current = next;
                next as f32
            };
            left[index] *= gain;
            right[index] *= gain;
            index += 1;
        }
    }
}

fn ref_apply_output_gain_smoothers(
    left: &mut [f32],
    right: &mut [f32],
    out_smoother: &mut RefSmoother,
    cal_out_smoother: &mut RefSmoother,
) {
    if out_smoother.is_settled() && cal_out_smoother.is_settled() {
        let gain = (out_smoother.target as f32) * (cal_out_smoother.target as f32);
        out_smoother.current = out_smoother.target;
        cal_out_smoother.current = cal_out_smoother.target;
        if gain != 1.0 {
            for i in 0..left.len() {
                left[i] *= gain;
                right[i] *= gain;
            }
        }
        return;
    }
    for (l, r) in left.iter_mut().zip(right.iter_mut()) {
        let gain = out_smoother.tick() * cal_out_smoother.tick();
        *l *= gain;
        *r *= gain;
    }
}

fn direct_causal_fir_latency(signal: &[f32], ir: &[f32], latency: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; signal.len()];
    for (n, out_sample) in out.iter_mut().enumerate().skip(latency) {
        let m = n - latency;
        let max_k = ir.len().min(m + 1);
        let mut acc = 0.0f64;
        for (k, &h) in ir.iter().take(max_k).enumerate() {
            acc += f64::from(signal[m - k]) * f64::from(h);
        }
        *out_sample = acc as f32;
    }
    out
}

fn production_oracle(
    model_path: &Path,
    pair_input_mult: f32,
    pair_output_mult: f32,
    host_l: &[f32],
    host_r: &[f32],
    cab_ir: &[f32],
    cab_latency: usize,
) -> (Vec<f32>, Vec<f32>) {
    let mut model_in_l = host_l.to_vec();
    let mut model_in_r = host_r.to_vec();
    let mut input_smoother = RefSmoother::new(1.0, PROD_HOST_RATE, 20.0);
    let mut cal_in = RefSmoother::new(1.0, PROD_HOST_RATE, 20.0);
    cal_in.set_target(pair_input_mult);
    cal_in.snap_to_target();
    for offset in (0..PROD_TOTAL).step_by(PROD_BLOCK) {
        let end = (offset + PROD_BLOCK).min(PROD_TOTAL);
        if offset == PROD_WARMUP {
            input_smoother.set_target(INPUT_GAIN_STEP);
        }
        input_smoother
            .apply_block_stereo(&mut model_in_l[offset..end], &mut model_in_r[offset..end]);
        cal_in.apply_block_stereo(&mut model_in_l[offset..end], &mut model_in_r[offset..end]);
    }

    let data = oracle_model_data(model_path);
    let oracle_in_l: Vec<f64> = model_in_l.iter().map(|&v| f64::from(v)).collect();
    let oracle_in_r: Vec<f64> = model_in_r.iter().map(|&v| f64::from(v)).collect();
    let model_out_l: Vec<f32> = oracle_forward(&data, &oracle_in_l, &PrecisionConfig::default())
        .into_iter()
        .map(|v| v as f32)
        .collect();
    let model_out_r: Vec<f32> = oracle_forward(&data, &oracle_in_r, &PrecisionConfig::default())
        .into_iter()
        .map(|v| v as f32)
        .collect();

    let mut cab_l = direct_causal_fir_latency(&model_out_l, cab_ir, cab_latency);
    let mut cab_r = direct_causal_fir_latency(&model_out_r, cab_ir, cab_latency);

    let r = (-(2.0 * std::f64::consts::PI * 5.0) / f64::from(PROD_HOST_RATE)).exp();
    let b0 = (1.0 + r) * 0.5;
    let b1 = -b0;
    let a1 = -r;
    let (mut z1_l, mut z1_r) = (0.0f64, 0.0f64);
    let mut out_smoother = RefSmoother::new(1.0, PROD_HOST_RATE, 20.0);
    let mut cal_out = RefSmoother::new(1.0, PROD_HOST_RATE, 20.0);
    cal_out.set_target(pair_output_mult);
    cal_out.snap_to_target();
    for offset in (0..PROD_TOTAL).step_by(PROD_BLOCK) {
        let end = (offset + PROD_BLOCK).min(PROD_TOTAL);
        if offset == PROD_WARMUP {
            out_smoother.set_target(REALTIME_DB_MULT);
        }
        for i in offset..end {
            let xl = f64::from(cab_l[i]);
            let yl = b0.mul_add(xl, z1_l);
            z1_l = b1.mul_add(xl, -a1 * yl);
            cab_l[i] = yl as f32;

            let xr = f64::from(cab_r[i]);
            let yr = b0.mul_add(xr, z1_r);
            z1_r = b1.mul_add(xr, -a1 * yr);
            cab_r[i] = yr as f32;
        }
        ref_apply_output_gain_smoothers(
            &mut cab_l[offset..end],
            &mut cab_r[offset..end],
            &mut out_smoother,
            &mut cal_out,
        );
    }
    (cab_l, cab_r)
}

fn production_shifted_esr(produced: &[f32], expected: &[f32], start: usize, shift: isize) -> f64 {
    let p = &produced[start..start + PROD_MEASURE];
    let e_start = start as isize + shift;
    let e = &expected[e_start as usize..e_start as usize + PROD_MEASURE];
    compute_esr(e, p)
}

#[test]
fn production_default_chain_transient_zero_shift_against_oracle() {
    let model_path = production_fixture_model();
    let cab_path = production_cab_fixture();
    let pair = ModelLoader::from_path(&model_path)
        .channel_mode(ChannelMode::DualMono)
        .load(&SystemSnapshot::capture())
        .expect("load production fixture model");

    let loaded_ir =
        CabSimLoadedIr::load_from_path(&cab_path, PROD_HOST_RATE, IrLevelPolicy::Preserved)
            .expect("load production cabinet fixture");
    let cab_ir = loaded_ir.samples_l.clone();
    let cab_pair = CabSimPair::from_loaded_ir(&loaded_ir, 128).expect("build cabinet pair");
    let cab_latency = cab_pair.partition_size();
    assert_eq!(cab_latency, 128);

    let mut host_l = vec![0.0f32; PROD_TOTAL];
    let mut host_r = vec![0.0f32; PROD_TOTAL];
    for i in 0..PROD_TOTAL {
        let t = i as f32 / PROD_HOST_RATE as f32;
        let tau = std::f32::consts::TAU;
        host_l[i] = 0.22 * (tau * 440.0 * t).sin() + 0.05 * (tau * 660.0 * t + 0.2).sin();
        host_r[i] = 0.19 * (tau * 330.0 * t + 0.4).sin() + 0.04 * (tau * 550.0 * t).sin();
    }
    host_l[PROD_WARMUP] += 0.25;
    host_r[PROD_WARMUP] -= 0.20;

    let mut harness = RtSwapHarness::new_production_defaults(
        PROD_HOST_RATE,
        MODEL_RATE,
        GateConfig::default_on(),
        GateMode::Musical,
    )
    .expect("production harness construction");
    assert!(harness.dc_blocker_enabled());
    harness.push_load_model(
        pair.model_l,
        pair.model_r,
        pair.input_mult_adj,
        pair.output_mult_adj,
        pair.sample_rate,
    );
    harness.push_cabsim(Some(cab_pair));

    let mut produced_l = Vec::with_capacity(PROD_TOTAL);
    let mut produced_r = Vec::with_capacity(PROD_TOTAL);
    for offset in (0..PROD_TOTAL).step_by(PROD_BLOCK) {
        let end = (offset + PROD_BLOCK).min(PROD_TOTAL);
        if offset == PROD_WARMUP {
            assert!(
                !harness.musical_gate_attenuating(),
                "default Musical gate must be fully open before the transient window"
            );
            harness.push_input_gain(INPUT_GAIN_STEP);
            harness.push_output_gain(REALTIME_DB_MULT);
        }
        let mut in_l = host_l[offset..end].to_vec();
        let mut in_r = host_r[offset..end].to_vec();
        let n_pw = harness.run_callback(&mut in_l, &mut in_r, end - offset);
        produced_l.extend_from_slice(&harness.out_l()[..n_pw]);
        produced_r.extend_from_slice(&harness.out_r()[..n_pw]);
    }
    assert_eq!(harness.applied_cab_latency(), cab_latency as u32);

    let (expected_l, expected_r) = production_oracle(
        &model_path,
        pair.input_mult_adj,
        pair.output_mult_adj,
        &host_l,
        &host_r,
        &cab_ir,
        cab_latency,
    );

    let start = PROD_WARMUP;
    let esr_l = production_shifted_esr(&produced_l, &expected_l, start, 0);
    let esr_r = production_shifted_esr(&produced_r, &expected_r, start, 0);
    let mut worst_control = f64::INFINITY;
    for sh in [-3isize, -2, -1, 1, 2, 3] {
        for (channel, produced, expected) in [
            ("L", &produced_l, &expected_l),
            ("R", &produced_r, &expected_r),
        ] {
            let esr = production_shifted_esr(produced, expected, start, sh);
            println!("// Control: production-default {channel} shift={sh:+} ESR={esr:.3e}");
            worst_control = worst_control.min(esr);
        }
    }
    let diff: f64 = produced_l[start..start + PROD_MEASURE]
        .iter()
        .zip(&produced_r[start..start + PROD_MEASURE])
        .map(|(l, r)| (f64::from(*l) - f64::from(*r)).powi(2))
        .sum::<f64>()
        / PROD_MEASURE as f64;
    assert!(
        diff > 1e-6,
        "L/R channels must stay distinct through the stereo dual-mono path (diff={diff:.3e})"
    );
    println!(
        "// Measured: production-default 48000Hz native block={PROD_BLOCK} gate=default_on/musical(open) dc=5Hz smoothing=20Hz ramp(cab_ir={cab_latency}) channels=dual-mono-distinct window={PROD_MEASURE} shift=0 ESR_L={esr_l:.3e} ESR_R={esr_r:.3e} gate={PROD_ESR_GATE:.0e}"
    );
    assert!(
        esr_l < PROD_ESR_GATE && esr_r < PROD_ESR_GATE,
        "production-default chain zero-shift ESR exceeded gate: L={esr_l:.3e}, R={esr_r:.3e}, gate={PROD_ESR_GATE:.0e}"
    );
    assert!(
        worst_control > PROD_SENSITIVITY_FLOOR,
        "production-default shifted control ESR {worst_control:.3e} below sensitivity floor {PROD_SENSITIVITY_FLOOR:.0e}"
    );
}
