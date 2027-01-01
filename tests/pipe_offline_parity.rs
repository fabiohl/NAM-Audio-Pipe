// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
#![cfg(feature = "testing")]

//! Offline end-to-end fidelity: the full NAM-Audio-Pipe DSP chain vs the
//! engine's f64 reference oracle.
//!
//! Unlike the Pipe-internal `stereo_fidelity`/`cabsim_partition_latency`
//! harnesses — which prove self-consistency — this test feeds the *complete*
//! production pipeline (`RtSwapHarness`: input gate/gain → resampler → model →
//! resampler → output gain) and compares the delivered host-rate waveform
//! against an independent f64 oracle run over the same model and input.
//!
//! Coverage: WaveNet A1, SlimmableContainer A2 and LSTM at 48 kHz (native,
//! resampler bypass) with a contract-level hard gate, plus resampled-path
//! gates at 44.1 kHz and 96 kHz (see [`RATES`]). Cross-rate wrapper conversion
//! uses the minimum-phase `NamResampler` matching the pipeline's embedded
//! streaming resampler so model parity against the `f64` and C++ oracles is
//! isolated without linear-vs-minimum-phase dispersion (the independent `f64`
//! linear-phase resampler oracle is reserved for linear-phase / phase-invariant
//! checks).
//!
//! ## Host-qualified native gate
//!
//! On x86_64 the native-rate gate for each fixture is the engine contract's
//! safety envelope (`max(esr_f64 × 10, 1e-12)`). On aarch64 the LSTM case uses
//! a host-qualified gate: the engine f64 baselines are host-stable (the
//! `aarch64` contract matches `x86`), but the full production chain compiled
//! for generic aarch64 (NEON) measures 2.719e-11 at 48 kHz on the hosted
//! runner — 2.4× the x86-64-v3 chain. [`AARCH64_LSTM_NATIVE_ESR_GATE`] keeps a
//! 3.7× margin over that measurement; A1/A2 and the resampled rates are
//! unchanged.
//!
//! ## Stimulus choice
//!
//! The oracle is calibrated against a low-amplitude log-free sweep — the very
//! stimulus the engine's own `reference_oracle_f64` parity tests use
//! (`gen_sweep`: 220→880 Hz, amplitude 0.3, tail-window comparison). The engine
//! quality contract's `esr_f64` baselines hold in that regime. Feeding the
//! high-amplitude broadband `stress_signal_v2` instead drives the model far
//! outside f32-vs-f64 agreement (measured ≈ 9e-4 for A1) and is therefore *not*
//! a valid oracle comparison; the sweep is used here for the same reason.
//!
//! The whole suite is `#[ignore]`d: it renders the f64 oracle over full signals
//! and belongs to the long suite, not the fast CI path. Run it with
//! `cargo test --features testing -- --ignored`.
//!
//! The f64 oracle is compiled into the engine `testing` module, so the fixture
//! graph stays self-contained (see `tests/fixtures/.manifest.sha256`). When a
//! NAMCore C++ render binary is provisioned (`NAM_CORE_RENDER_BIN`, exported by
//! the hosted workflow), the same case is additionally compared against the C++
//! oracle. `NAM_REQUIRE_CPP_ORACLE=1` (strict mode) makes its absence fatal.
//!
//! Receipt provenance: each case prints `FIXTURE_SHA256[<label>]` (the model
//! fixture digest, for `pipe_long_receipt append --fixture-sha256`). The
//! in-process f64 oracle has no external artifact, so `ORACLE_SHA256` is
//! emitted only for the provisioned C++ render binary.

#[path = "common/temp_dir.rs"]
mod temp_dir;

use nam_audio_pipe::standalone::cli::GateConfig;
use nam_audio_pipe::standalone::pw_host::RtSwapHarness;
use neural_amp_modeler_rs::common::diagnostics::SystemSnapshot;
use neural_amp_modeler_rs::dsp::resampler::NamResampler;
use neural_amp_modeler_rs::loader::nam_json::{NamModelData, parse_nam_json};
use neural_amp_modeler_rs::loader::{ChannelMode, ModelLoader};
use neural_amp_modeler_rs::testing::perceptual::{compute_esr, compute_snr_db};
use neural_amp_modeler_rs::testing::reference_oracle::{PrecisionConfig, oracle_forward};

use std::fs;
use std::path::{Path, PathBuf};

/// Model native rate of every committed fixture (the oracle and sweep are
/// always evaluated at 48 kHz; the host rate may differ).
const MODEL_RATE: u32 = 48_000;
/// Host quantum per callback (frames at the host rate).
const BLOCK: usize = 128;
/// Warmup length at the model rate — the oracle-vs-production transient settles
/// well before this, so it is excluded from the comparison.
const WARMUP_48K: usize = 24_000;
/// Compared tail length (host-rate samples) — long enough to be representative,
/// short enough to stay past any cold-start history mismatch.
const MEASURE: usize = 4_096;
/// Extra model-rate samples appended after the measured tail so that the
/// trailing comparison window is fully post-warmup at every host rate (the
/// host-rate window is `MEASURE` samples regardless of the rate).
const STIM_TAIL_48K: usize = 2_048;
/// Extra host-rate samples trimmed from the tail after latency alignment.
const EDGE_GUARD: usize = 32;
/// Diagnostic-only fixed shift (host samples) reported next to the best alignment.
const DIAG_SHIFT: isize = 34;

/// Log-free sine sweep `f0 → f1` with a given amplitude.
#[derive(Debug, Clone, Copy)]
struct Sweep {
    f0: f64,
    f1: f64,
    amplitude: f64,
}

/// Left stimulus: 220→880 Hz, amplitude 0.3 (engine oracle-test stimulus).
const SWEEP_L: Sweep = Sweep {
    f0: 220.0,
    f1: 880.0,
    amplitude: 0.3,
};

/// Right stimulus: distinct band and amplitude, so a swapped, truncated or
/// duplicated channel cannot satisfy both gates.
const SWEEP_R: Sweep = Sweep {
    f0: 330.0,
    f1: 1320.0,
    amplitude: 0.2,
};

/// `(label, fixture, hard ESR gate at native 48 kHz on x86_64)`.
///
/// Gates derive from the engine quality contract's *safety* envelope
/// (`max(baseline × 10, 1e-12)`) applied to the production-vs-f64 baseline
/// (`esr_f64`) recorded in `NeuralAmpModeler-rs/docs/quality-contract_x86_zen3_laptop.json`:
///   wavenet-a1-standard 1.05e-13, slim-a2-example 7.18e-14 (native oracle), lstm-official 2.71e-12.
/// For `lstm.nam`, the asymmetric `SWEEP_R` (330→1320 Hz, amplitude 0.2) measures
/// `2.589e-11` (105.87 dB) through the full pipeline vs `1.154e-11` (109.38 dB) on
/// `SWEEP_L`, so `5.5e-11` retains a ~2.1x safety margin over the observed floor.
/// aarch64 keeps these values except for the native-rate LSTM case; see
/// [`AARCH64_LSTM_NATIVE_ESR_GATE`].
// Measured: A1@48000[f64]=1.109e-13 (129.55 dB), A2@48000[f64]=7.310e-14 (131.36 dB),
//           LSTM@48000[f64/L]=1.154e-11 (109.38 dB), [f64/R]=2.589e-11 (105.87 dB).
const FIXTURES: [(&str, &str, f64); 3] = [
    ("A1", "wavenet_a1_standard.nam", 1.05e-12),
    ("A2", "a2_example.nam", 1.0e-12),
    ("LSTM", "lstm.nam", 5.5e-11),
];

/// aarch64 override for the native-rate LSTM case.
///
/// Measured on `ubuntu-26.04-arm` (2026-12-15, fixture sha256
/// `df9f78c4…e56234a`, SNR 105.66 dB): the full production chain yields ESR
/// 2.719e-11, against 1.115e-11 on x86-64-v3. The engine f64 baselines are
/// host-stable (`quality-contract_aarch64_graviton4_c8g.json` matches x86), so
/// this is the Pipe chain's host-specific f32 floor, not a model-kernel
/// change. 1.0e-10 keeps a 3.7× margin and still fails a real 3.7× regression.
const AARCH64_LSTM_NATIVE_ESR_GATE: f64 = 1.0e-10;

fn native_esr_gate(fixture: &str, x86_gate: f64) -> f64 {
    if cfg!(target_arch = "aarch64") && fixture == "lstm.nam" {
        AARCH64_LSTM_NATIVE_ESR_GATE
    } else {
        x86_gate
    }
}

/// `(host_rate, nam_rate, esr_gate, snr_gate_db)`.
///
/// 48 kHz is the contract's native row: the resampler bypasses and the
/// comparison reaches the f64 floor, so the gate is the contract's safety
/// envelope (`esr_gate = 0.0` selects the per-fixture native gate) paired with
/// an explicit `100.0 dB` SNR floor (measured LSTM floor ≈ 109.5 dB).
///
/// 44.1 kHz exercises the active resampler. Under the round-trip oracle
/// methodology (`host → model rate → oracle → host`), 44.1 kHz lands on the same
/// numerical floor as 48 kHz (`ESR ≤ 9.890e-12`, `SNR ≥ 110.05 dB`). The gate
/// keeps a 100× ESR margin (`1.0e-9`) and a 20 dB SNR margin (`90.0 dB`),
/// failing on any resampler accuracy or gain-staging regression instead of only
/// catching gross NaN/silence breakage.
///
/// Measured (2026-11-23, `cargo test --locked --features testing --release --test
/// pipe_offline_parity -- --ignored`, NAMCore C++ oracle
/// `ORACLE_SHA256=6f14412f…a0d6`, tail window 4_096 samples, BLOCK 128,
/// resampler latency 11 samples at 44.1 kHz):
///   A1   48 kHz: f64 1.418e-13 / C++ 1.854e-13, SNR 128.48 / 127.32 dB
///   A2   48 kHz: f64 6.095e-14 / C++ 1.526e-13, SNR 132.15 / 128.16 dB
///   LSTM 48 kHz: f64 1.119e-11 / C++ 1.064e-11, SNR 109.51 / 109.73 dB
///   A1   44.1 kHz: f64 1.426e-13 / C++ 1.701e-13, SNR 128.46 / 127.69 dB
///   A2   44.1 kHz: f64 1.023e-13 / C++ 1.853e-13, SNR 129.90 / 127.32 dB
///   LSTM 44.1 kHz: f64 9.890e-12 / C++ 9.861e-12, SNR 110.05 / 110.06 dB
///
/// 96 kHz (added 2026-12-09): same resampled-path methodology; resampler
/// latency at 96 kHz host rate is 19 samples. Measured on that date
/// (f64 / C++):
///   A1   96 kHz: f64 1.039e-13 / C++ 1.359e-13, SNR 129.83 / 128.67 dB
///   A2   96 kHz: f64 1.134e-13 / C++ 2.329e-13, SNR 129.45 / 126.33 dB
///   LSTM 96 kHz: f64 1.020e-11 / C++ 1.044e-11, SNR 109.91 / 109.81 dB
/// Gate keeps the same 100× ESR / 20 dB SNR margin as 44.1 kHz.
const RATES: [(u32, u32, f64, f64); 3] = [
    (48_000, 48_000, 0.0, 100.0),
    (44_100, 48_000, 1.0e-9, 90.0),
    (96_000, 48_000, 1.0e-9, 90.0),
];

fn fixture_model(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/models")
        .join(name)
}

/// SHA-256 hex of a file, for the long-suite receipt's referenced-artifact
/// provenance (`FIXTURE_SHA256`). The f64 oracle is compiled in-process, so
/// `ORACLE_SHA256` is intentionally not emitted (no external oracle artifact).
fn sha256_file(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let bytes = fs::read(path).expect("read fixture for hashing");
    Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Digest registered for `models/<fixture>` in `tests/fixtures/.manifest.sha256`.
fn manifested_sha256(fixture: &str) -> String {
    let manifest = fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/.manifest.sha256"),
    )
    .expect("read fixture manifest");
    let wanted = format!("models/{fixture}");
    manifest
        .lines()
        .filter(|l| !l.starts_with('#'))
        .find_map(|l| {
            let (sha, path) = l.split_once("  ")?;
            (path == wanted).then(|| sha.to_string())
        })
        .unwrap_or_else(|| panic!("{fixture} is not registered in the fixtures manifest"))
}

/// Log-free sine sweep matching the engine oracle-test stimulus family.
fn gen_sweep(n: usize, sample_rate: f64, sweep: Sweep) -> Vec<f32> {
    let duration = n as f64 / sample_rate;
    (0..n)
        .map(|i| {
            let t = i as f64 / sample_rate;
            let phase = 2.0
                * std::f64::consts::PI
                * (sweep.f0 * t + 0.5 * (sweep.f1 - sweep.f0) * t * t / duration);
            (phase.sin() * sweep.amplitude) as f32
        })
        .collect()
}

/// Converts a mono signal `from_sr → to_sr` with the minimum-phase
/// `NamResampler` matching the pipeline's streaming resampler so model parity
/// against the `f64` and C++ oracles is isolated without linear-vs-minimum-phase
/// dispersion. Equal rates map to a plain copy.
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

fn resampler_latency_samples(host_sr: u32, nam_sr: u32) -> usize {
    if host_sr == nam_sr {
        return 0;
    }
    NamResampler::new(host_sr, nam_sr)
        .map(|r| r.latency_samples() as usize)
        .unwrap_or(0)
}

/// Diagnostic-only integer-shift realignment of `produced` against `expected`,
/// returning `(produced_aligned, expected_aligned)` of equal length.
#[cfg(test)]
fn shift_pair<'a>(
    produced: &'a [f32],
    expected: &'a [f32],
    shift: isize,
) -> (&'a [f32], &'a [f32]) {
    if shift >= 0 {
        let s = shift as usize;
        let n = produced.len().min(expected.len().saturating_sub(s));
        (&produced[..n], &expected[s..s + n])
    } else {
        let s = (-shift) as usize;
        let n = expected.len().min(produced.len().saturating_sub(s));
        (&produced[s..s + n], &expected[..n])
    }
}

/// Loads the oracle view of a fixture.
///
/// A `SlimmableContainer` root is not understood by `oracle_forward` (it would
/// return silence); the active submodel — the last entry, matching the engine
/// container's default `active_index = len - 1` with no slimmable swap — is
/// extracted and fed instead. Calibration still comes from the container's
/// top-level metadata (handled by the caller's loader pair).
fn oracle_model_data(path: &Path) -> NamModelData {
    let json = fs::read_to_string(path).expect("read oracle fixture");
    let data = parse_nam_json(&json).expect("parse oracle fixture");
    if data.architecture == "SlimmableContainer" {
        let subs = data
            .config
            .submodels
            .as_ref()
            .expect("SlimmableContainer without submodels");
        let last = subs.last().expect("SlimmableContainer with zero submodels");
        let inner = last.get("model").expect("submodel entry without `model`");
        serde_json::from_value(inner.clone()).expect("submodel does not parse as NamModelData")
    } else {
        data
    }
}

/// Where the C++ oracle binary came from. Printed next to every oracle run so
/// a receipt can distinguish an explicit operator override from a discovered
/// build; the SHA-256 line identifies the bytes executed but does not by
/// itself attest how they were produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OracleSource {
    /// `NAM_CORE_RENDER_BIN` — explicit operator/CI selection (authoritative).
    EnvOverride,
    /// Engine fixture helper (`render_bin_path`) for the linked engine build.
    EngineFallback,
}

impl OracleSource {
    fn tag(self) -> &'static str {
        match self {
            OracleSource::EnvOverride => "env-override",
            OracleSource::EngineFallback => "engine-fallback",
        }
    }
}

/// Resolves the NAMCore C++ render binary and its provenance.
///
/// `NAM_CORE_RENDER_BIN` is authoritative (exported by the hosted workflow).
/// An explicit value that does not point at a file is a hard failure in every
/// mode — never a silent fall-through to the fallback build. When the variable
/// is unset, the engine's fixture helper resolves the render build of the
/// linked engine checkout. `NAM_REQUIRE_CPP_ORACLE=1` turns genuine absence
/// into a hard failure instead of a tracked skip.
fn cpp_oracle_bin() -> Option<(PathBuf, OracleSource)> {
    if let Ok(val) = std::env::var("NAM_CORE_RENDER_BIN") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some((p, OracleSource::EnvOverride));
            }
            panic!(
                "NAM_CORE_RENDER_BIN is set but does not point at a file: {}. \
                 Refusing to fall back to a discovered binary; fix or unset the variable.",
                p.display()
            );
        }
    }
    let fallback = neural_amp_modeler_rs::testing::fixtures::render_bin_path();
    fallback
        .is_file()
        .then_some((fallback, OracleSource::EngineFallback))
}

fn oracle_required() -> bool {
    std::env::var("NAM_REQUIRE_CPP_ORACLE").as_deref() == Ok("1")
}

/// Renders the same model-rate input through the C++ NAMCore oracle and returns
/// the host-rate expected curve (calibrated and resampled like the f64 path).
fn cpp_expected(
    bin: &Path,
    model_path: &Path,
    oracle_input: &[f32],
    input_mult_adj: f32,
    output_mult_adj: f32,
    host_rate: u32,
    tmp_dir: &Path,
) -> Vec<f32> {
    let scaled: Vec<f32> = oracle_input.iter().map(|&s| s * input_mult_adj).collect();
    let stem = model_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("model");
    let wav_in = tmp_dir.join(format!("cpp_in_{stem}_{host_rate}.wav"));
    let wav_out = tmp_dir.join(format!("cpp_out_{stem}_{host_rate}.wav"));
    neural_amp_modeler_rs::testing::wav::write_wav_f32(&wav_in, &scaled, MODEL_RATE)
        .expect("write C++ oracle input WAV");
    let output = std::process::Command::new(bin)
        .arg(model_path)
        .arg(&wav_in)
        .arg(&wav_out)
        .output()
        .unwrap_or_else(|e| panic!("failed to execute NAMCore render {bin:?}: {e}"));
    assert!(
        output.status.success(),
        "{host_rate}: NAMCore render is present but failed (exit {:?}): {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let (raw, _rate) = neural_amp_modeler_rs::testing::wav::read_wav_f32(&wav_out)
        .expect("read C++ oracle output WAV");
    let calibrated: Vec<f32> = raw.iter().map(|&s| s * output_mult_adj).collect();
    reference_resample(&calibrated, MODEL_RATE, host_rate)
}

/// ESR/SNR of one candidate integer shift over the trailing `MEASURE` window.
/// Returns `None` when the window would not be fully post-warmup in produced
/// coordinates (a window that starts inside the transient is not evidence).
fn window_metrics(
    produced: &[f32],
    expected: &[f32],
    shift: isize,
    warm: usize,
) -> Option<(f64, f64)> {
    let overlap_end = produced.len().min(expected.len());
    let (a, b) = shift_pair(&produced[..overlap_end], &expected[..overlap_end], shift);
    let end = a.len().checked_sub(EDGE_GUARD)?;
    let start = end.checked_sub(MEASURE)?;
    let produced_start = start + shift.min(0).unsigned_abs();
    if produced_start < warm {
        return None;
    }
    Some((
        compute_esr(&b[start..end], &a[start..end]),
        compute_snr_db(&b[start..end], &a[start..end]),
    ))
}

/// Best integer alignment within `latency ± 16`, minimising ESR over the
/// post-warmup window. Returns `(shift, esr, snr_db)`.
fn align_tail(
    produced: &[f32],
    expected: &[f32],
    latency: usize,
    warm: usize,
) -> Option<(isize, f64, f64)> {
    let mut best: Option<(isize, f64, f64)> = None;
    for sh in -(latency as isize) - 16..=(latency as isize) + 16 {
        let Some((esr, snr)) = window_metrics(produced, expected, sh, warm) else {
            continue;
        };
        if best.is_none_or(|(_, best_esr, _)| esr < best_esr) {
            best = Some((sh, esr, snr));
        }
    }
    best
}

/// Aligns one channel of `produced` against `expected`, prints the
/// `// Measured:` evidence and enforces the contract gates. Returns `(esr, snr_db)`.
fn compare_channel(
    tag: &str,
    host_rate: u32,
    produced: &[f32],
    expected: &[f32],
    latency: usize,
    gates: (f64, f64),
) -> (f64, f64) {
    assert!(
        produced.iter().chain(expected).all(|s| s.is_finite()),
        "{tag}: non-finite sample in compared signal"
    );
    let warm = warmup_host_samples(host_rate);
    let (align, esr, snr_db) = align_tail(produced, expected, latency, warm).unwrap_or_else(|| {
        panic!(
            "{tag}: no fully post-warmup window of {MEASURE} samples (produced={}, expected={})",
            produced.len(),
            expected.len()
        )
    });
    let (esr_gate, snr_gate) = gates;
    let effective_snr = if snr_gate > 0.0 {
        snr_gate
    } else {
        f64::NEG_INFINITY
    };

    println!(
        "// Measured: {tag}  ESR={esr:.3e} (gate {:.2e})  SNR={snr_db:.2} dB (gate {effective_snr:.1} dB)  align={align:+}  lat={latency}  n={MEASURE}",
        if esr_gate > 0.0 { esr_gate } else { f64::NAN },
    );

    if esr_gate > 0.0 {
        assert!(
            esr < esr_gate,
            "{tag}: ESR {esr:.3e} exceeds gate {esr_gate:.2e}"
        );
    }
    if snr_gate > 0.0 {
        assert!(
            snr_db > effective_snr,
            "{tag}: SNR {snr_db:.2} dB below gate {effective_snr:.1} dB"
        );
    }
    (esr, snr_db)
}

/// Emits one matrix cell per `(fixture, host_rate, oracle)`. The cell passes only
/// when every channel passed; it reports the worst ESR and the lowest SNR.
fn report_cell(label: &str, host_rate: u32, oracle: &str, channels: &[(f64, f64)]) {
    let esr = channels
        .iter()
        .map(|c| c.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let snr_db = channels.iter().map(|c| c.1).fold(f64::INFINITY, f64::min);
    println!(
        "TEST_RESULT[offline_parity_{label}_{host_rate}_{oracle}]=PASS esr={esr:.3e} snr_db={snr_db:.2}"
    );
}

/// Host-rate index of the end of the warmup at the model rate.
fn warmup_host_samples(host_rate: u32) -> usize {
    (WARMUP_48K as u64 * host_rate as u64 / MODEL_RATE as u64) as usize
}

/// Model-rate stimulus length: warmup + measured tail + post-window tail.
const STIM_LEN_48K: usize = WARMUP_48K + MEASURE + STIM_TAIL_48K;

/// Feeds both channels through the production harness one quantum at a time and
/// returns the host-rate `[left, right]` output and input. Every callback must
/// deliver exactly the frames it was given (no dropped or short quanta).
fn drive_harness(
    label: &str,
    harness: &mut RtSwapHarness,
    host_rate: u32,
) -> ([Vec<f32>; 2], [Vec<f32>; 2]) {
    let host_in = [
        reference_resample(
            &gen_sweep(STIM_LEN_48K, MODEL_RATE as f64, SWEEP_L),
            MODEL_RATE,
            host_rate,
        ),
        reference_resample(
            &gen_sweep(STIM_LEN_48K, MODEL_RATE as f64, SWEEP_R),
            MODEL_RATE,
            host_rate,
        ),
    ];
    let total = host_in[0].len();
    assert_eq!(
        host_in[1].len(),
        total,
        "{label}: channel stimuli differ in length"
    );
    let mut produced: [Vec<f32>; 2] = [Vec::with_capacity(total), Vec::with_capacity(total)];
    let mut offset = 0usize;
    while offset < total {
        let n = BLOCK.min(total - offset);
        let mut in_l = host_in[0][offset..offset + n].to_vec();
        let mut in_r = host_in[1][offset..offset + n].to_vec();
        let n_pw = harness.run_callback(&mut in_l, &mut in_r, n);
        assert_eq!(
            n_pw, n,
            "{label}@{host_rate}: callback at frame {offset} delivered {n_pw}/{n} frames"
        );
        produced[0].extend_from_slice(&harness.out_l()[..n]);
        produced[1].extend_from_slice(&harness.out_r()[..n]);
        offset += n;
    }
    assert_eq!(produced[0].len(), total, "{label}: left output total");
    assert_eq!(produced[1].len(), total, "{label}: right output total");
    (produced, host_in)
}

/// Renders the f64 oracle for one channel and returns the host-rate expected
/// curve plus the model-rate oracle input (needed by the C++ render).
fn f64_expected(
    oracle_data: &NamModelData,
    host_input: &[f32],
    host_rate: u32,
    input_mult_adj: f32,
    output_mult_adj: f32,
) -> (Vec<f32>, Vec<f32>) {
    let oracle_input = reference_resample(host_input, host_rate, MODEL_RATE);
    let oracle_in_f64: Vec<f64> = oracle_input
        .iter()
        .map(|&s| (s as f64) * (input_mult_adj as f64))
        .collect();
    let oracle_out = oracle_forward(oracle_data, &oracle_in_f64, &PrecisionConfig::default());
    let oracle_scaled: Vec<f32> = oracle_out
        .iter()
        .map(|&s| (s * output_mult_adj as f64) as f32)
        .collect();
    (
        reference_resample(&oracle_scaled, MODEL_RATE, host_rate),
        oracle_input,
    )
}

/// Runs one `(fixture, host_rate)` fidelity comparison on both channels.
fn run_case(
    label: &str,
    fixture: &str,
    host_rate: u32,
    nam_rate: u32,
    esr_gate: f64,
    snr_gate: f64,
) {
    let model_path = fixture_model(fixture);
    assert!(model_path.exists(), "missing fixture {model_path:?}");
    assert_eq!(
        sha256_file(&model_path),
        manifested_sha256(fixture),
        "{label}: fixture digest differs from tests/fixtures/.manifest.sha256"
    );

    // 1. Production load path (same loader the standalone uses), then harness.
    let pair = ModelLoader::from_path(&model_path)
        .channel_mode(ChannelMode::DualMono)
        .load(&SystemSnapshot::capture())
        .unwrap_or_else(|e| panic!("{label}: model load failed: {e}"));

    let mut harness = RtSwapHarness::new_with_gate_config(host_rate, nam_rate, GateConfig::Off)
        .unwrap_or_else(|e| panic!("{label}: harness construction failed: {e}"));
    harness.push_load_model(
        pair.model_l,
        pair.model_r,
        pair.input_mult_adj,
        pair.output_mult_adj,
        pair.sample_rate,
    );

    // 2. Stimulus through the full production chain; per-callback cardinality.
    let (produced, host_in) = drive_harness(label, &mut harness, host_rate);

    // 3. Independent f64 reference per channel over the same model-rate input.
    let oracle_data = oracle_model_data(&model_path);
    let latency = resampler_latency_samples(host_rate, nam_rate);
    let cpp_bin = match cpp_oracle_bin() {
        Some(resolved) => Some(resolved),
        None => {
            if oracle_required() {
                panic!(
                    "{label}@{host_rate}: NAM_REQUIRE_CPP_ORACLE=1 but no NAMCore render binary was found"
                );
            }
            eprintln!("[STATUS] SKIP_CAPABILITY reason=\"cpp_render_unavailable\"");
            println!("ORACLE_SOURCE[cpp]=missing");
            None
        }
    };
    println!("FIXTURE_SHA256[{label}]={}", sha256_file(&model_path));

    let gates = (esr_gate, snr_gate);
    let mut f64_cells = Vec::with_capacity(2);
    let mut cpp_cells = Vec::with_capacity(2);
    let _tmp_dir_guard = if cpp_bin.is_some() {
        Some(
            crate::temp_dir::UniqueTempDir::new("nam_pipe_offline_parity")
                .expect("create unique offline parity temp dir"),
        )
    } else {
        None
    };
    let tmp_dir = _tmp_dir_guard
        .as_ref()
        .map_or_else(std::env::temp_dir, |g| g.path().to_path_buf());
    for (idx, channel) in ["L", "R"].into_iter().enumerate() {
        let (expected, oracle_input) = f64_expected(
            &oracle_data,
            &host_in[idx],
            host_rate,
            pair.input_mult_adj,
            pair.output_mult_adj,
        );
        f64_cells.push(compare_channel(
            &format!("{label}@{host_rate}[f64/{channel}]"),
            host_rate,
            &produced[idx],
            &expected,
            latency,
            gates,
        ));
        if let Some((bin, _)) = &cpp_bin {
            let cpp = cpp_expected(
                bin,
                &model_path,
                &oracle_input,
                pair.input_mult_adj,
                pair.output_mult_adj,
                host_rate,
                &tmp_dir,
            );
            cpp_cells.push(compare_channel(
                &format!("{label}@{host_rate}[cpp/{channel}]"),
                host_rate,
                &produced[idx],
                &cpp,
                latency,
                gates,
            ));
        }
    }
    report_cell(label, host_rate, "f64", &f64_cells);
    if let Some((bin, source)) = cpp_bin {
        println!("ORACLE_SOURCE[cpp]={} path={}", source.tag(), bin.display());
        println!("ORACLE_SHA256[cpp]={}", sha256_file(&bin));
        report_cell(label, host_rate, "cpp", &cpp_cells);
    }
}

/// Full offline chain parity across every fixture and all host rates in `RATES`.
#[test]
#[ignore = "renders the f64 and NAMCore C++ oracles over full signals — long suite, run with --ignored"]
fn pipe_offline_full_chain_parity() {
    for (host_rate, nam_rate, esr_gate, snr_gate) in RATES {
        for (label, fixture, native_esr) in FIXTURES {
            let gate = if host_rate == MODEL_RATE {
                native_esr_gate(fixture, native_esr)
            } else {
                esr_gate
            };
            run_case(label, fixture, host_rate, nam_rate, gate, snr_gate);
        }
    }
}

/// Per-stage diagnostic for LSTM precision at native 48 kHz (useful for
/// inspecting the aarch64 2.4x floor vs x86-64-v3) and at 192 kHz (4x host
/// resampling path).
#[test]
#[ignore = "diagnostic: compares LSTM native 48 kHz and resampled 192 kHz stages against the f64 oracle"]
fn pipe_offline_lstm_stage_diagnostics() {
    let model_path = fixture_model("lstm.nam");
    assert!(model_path.exists(), "missing fixture {model_path:?}");
    let sys = SystemSnapshot::capture();
    let oracle_data = oracle_model_data(&model_path);

    for (label, host_rate) in [("LSTM@48k", MODEL_RATE), ("LSTM@192k", 192_000u32)] {
        let pair = ModelLoader::from_path(&model_path)
            .channel_mode(ChannelMode::DualMono)
            .load(&sys)
            .unwrap_or_else(|e| panic!("{label}: model load failed: {e}"));
        let mut harness =
            RtSwapHarness::new_with_gate_config(host_rate, MODEL_RATE, GateConfig::Off)
                .unwrap_or_else(|e| panic!("{label}: harness construction failed: {e}"));
        harness.push_load_model(
            pair.model_l,
            pair.model_r,
            pair.input_mult_adj,
            pair.output_mult_adj,
            pair.sample_rate,
        );

        let (produced, host_in) = drive_harness(label, &mut harness, host_rate);
        let (expected, _) = f64_expected(
            &oracle_data,
            &host_in[0],
            host_rate,
            pair.input_mult_adj,
            pair.output_mult_adj,
        );
        let latency = resampler_latency_samples(host_rate, MODEL_RATE);
        let warm = warmup_host_samples(host_rate);
        for sh in [0, DIAG_SHIFT, -DIAG_SHIFT] {
            match window_metrics(&produced[0], &expected, sh, warm) {
                Some((esr, snr)) => {
                    println!("STAGE_DIAG[{label}] shift={sh:+} esr={esr:.3e} snr_db={snr:.2}")
                }
                None => println!("STAGE_DIAG[{label}] shift={sh:+} window=not_post_warmup"),
            }
        }
        let (best_sh, esr, snr) = align_tail(&produced[0], &expected, latency, warm)
            .unwrap_or_else(|| panic!("{label}: no fully post-warmup window"));
        println!(
            "STAGE_DIAG[{label}] arch={} latency={latency} best_shift={best_sh:+} esr={esr:.3e} snr_db={snr:.2}",
            std::env::consts::ARCH
        );
        assert!(
            esr.is_finite() && snr.is_finite(),
            "{label}: non-finite metric"
        );
    }
}
