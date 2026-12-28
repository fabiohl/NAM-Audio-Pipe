// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! PGO profiling workload — exercises the full DSP pipeline over a **coverage
//! matrix** with a deterministic synthetic stress signal, without requiring a
//! PipeWire daemon.
//!
//! Generates `.profraw` profiles representative of the RT callback hot-path
//! (gate → resampler → inference → oversample → cabsim → bridge → recording).
//!
//! # Coverage matrix
//!
//! | Dimension            | Values                     | Weight (typical use)                       |
//! |----------------------|----------------------------|--------------------------------------------|
//! | Host rate            | 44.1 / 48 / 96 kHz         | 0.25 / **0.50** / 0.25 (PipeWire default)  |
//! | Quantum (frames)     | 32 / 64 / 128 / 256 / 512 / 1024 | **0.10** / **0.40** / 0.15 / 0.20 / 0.10 / 0.05 (64 dominant; 128 is the PipeWire-common quantum, 32/1024 close the tail coverage gap) |
//! | Topology             | A1 / A2 / LSTM (WaveNet)   | 1/3 each (mandatory)                       |
//! | Oversampling         | Off / 2× / 4×              | **0.60** / 0.20 / 0.20 (Live first)        |
//! | CabSim               | IR / bypass                | **0.70** / 0.30 (IR is the default path)   |
//! | Recording            | on / off (`--record`)      | 0.50 / 0.50 (both halves are profiled)     |
//! | Gate                 | on / off (`--gate`)        | 0.50 / 0.50 (both halves are profiled)     |
//!
//! The total simulation budget is distributed by weight across every cell of
//! the cross product (models × rates × quantums × oversampling × CabSim ×
//! recording × gate), with a per-cell floor (`--min-blocks`) so each combination is
//! **provably exercised** (fail-closed coverage, no silently skipped stage).
//!
//! # Fail-closed contract
//!
//! The workload is a profiling *gate*, not a best-effort sampler:
//!
//! * Any I/O error, JSON parse failure, model construction failure (WaveNet /
//!   LSTM) or resampler allocation failure terminates immediately with
//!   exit code 1 — there are no tolerant `continue` paths.
//! * The CabSim IR fixture [`cabsim_ir_pgo.wav`](tests/fixtures/models/cabsim_ir_pgo.wav)
//!   is **mandatory**: if it cannot be loaded, or if the stereo convolution is
//!   not executed on at least the `IR` cells of every model, the workload
//!   aborts. The `bypass` half of the matrix proves the no-IR path is also
//!   representative (zero-cost CabSim).
//! * All three oversampling modes (`Off`, `2x`, `4x`), all host rates
//!   (44.1/48/96 kHz) and all quantums (32/64/128/256/512/1024, 64 dominant)
//!   must be exercised.
//! * The recording path (`--record` halves) must push every processed block
//!   into the production recording transport (pool transport) and report a typed
//!   overrun count — an overrun is recorded, never silently dropped.
//! * The receipt proves **per-group, per-topology minimum progress** (frames
//!   and samples advanced through resampler / inference / oversample / cabsim
//!   / bridge / recording), never an aggregated global number.
//!   `no_stage_skipped` is only `true` when every mandatory gate above passed.
//!
//! # Deterministic CabSim IR fixture
//!
//! `tests/fixtures/models/cabsim_ir_pgo.wav` is a synthetic, public-domain
//! impulse response: 48 kHz, mono, 512 samples, PCM16, peak normalized to 0.95.
//! Sample `n` (t = n / 48000) follows:
//!
//! ```text
//! v(t) = exp(-400t)·sin(2π·1800·t)
//!      + 0.35·exp(-280t)·sin(2π·3200·t)
//!      - 0.12·exp(-200t)·sin(2π·450·t)
//! ```
//!
//! then normalized so the absolute peak equals 0.95 and quantized to 16-bit
//! PCM. The fixture manifest and freshness checks pin the committed file; the
//! formula above lets the fixture be re-derived and verified against them.

use neural_amp_modeler_rs::loader::dispatcher::build_model;
use neural_amp_modeler_rs::loader::nam_json::parse_nam_json;
use neural_amp_modeler_rs::models::{NamModel, StaticModel};
use neural_amp_modeler_rs::testing::stress::generate_stress_signal_v2_default;

use nam_audio_pipe::testing::bench::effective_model_sample_rate;

use std::process;

#[path = "pgo_workload/cli.rs"]
mod cli;
#[path = "pgo_workload/models.rs"]
mod models;
#[path = "pgo_workload/receipt.rs"]
mod receipt;
#[path = "pgo_workload/runner.rs"]
mod runner;

use cli::{GateArg, RecordArg, parse_cli};
use models::{
    TOPOLOGY_LSTM, TOPOLOGY_WAVENET_A1, TOPOLOGY_WAVENET_A2, WorkloadModel, resolve_ir_path,
    resolve_workload_models,
};
use receipt::{
    CABSIM_BYPASS_WEIGHT, CABSIM_IR_WEIGHT, CellRecord, Coverage, GATE_OFF, GATE_OFF_WEIGHT,
    GATE_ON, GATE_ON_WEIGHT, MODE_2X, MODE_4X, MODE_OFF, OS_WEIGHTS, ProgressReport,
    QUANTUM_WEIGHTS, QUANTUMS, RATE_WEIGHTS, RATES_HZ, REC_NO, REC_YES, RECORDING_NO_WEIGHT,
    RECORDING_YES_WEIGHT, WorkloadReceipt, write_receipt,
};
use runner::{CellConfig, CellProgress, run_cell};

/// Default total simulation budget (seconds of model audio) per matrix half.
/// Distributed across every cell by weight.
const DEFAULT_TOTAL_SECONDS: f64 = 10.0;
/// Per-cell block floor: every combination of the matrix must run at least
/// this many blocks so its hot-path instructions are provably in the profile.
const DEFAULT_MIN_BLOCKS_PER_CELL: u64 = 4;

fn init_progress_report(models: &[WorkloadModel]) -> ProgressReport {
    // Per-topology provisional accumulators. `min_blocks`/`min_frames` start at
    // u64::MAX and are tightened per cell (every topology runs cells). Group
    // minima start at 0 and are tightened only by cells that exercised the
    // group (`if > 0` guard in `record_cell_progress`) — an unexercised group
    // stays 0 and fails the fail-closed gate when mandatory for the invocation.
    let mut progress = ProgressReport::default();
    for topology in [TOPOLOGY_WAVENET_A1, TOPOLOGY_WAVENET_A2, TOPOLOGY_LSTM]
        .into_iter()
        .chain(models.iter().map(|m| m.topology.label()))
    {
        progress.min_blocks_per_topology.insert(topology, u64::MAX);
        progress.min_frames_per_topology.insert(topology, u64::MAX);
        for group in [
            "resampler",
            "inference",
            "oversample",
            "cabsim",
            "bridge",
            "recording",
        ] {
            progress
                .groups
                .entry(group)
                .or_default()
                .min_frames_per_topology
                .insert(topology, 0);
        }
    }
    progress
}

fn load_model_pair(
    model: &WorkloadModel,
) -> (Option<Box<StaticModel>>, Option<Box<StaticModel>>, u32) {
    let json_data = match std::fs::read_to_string(&model.path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!(
                "pgo_workload: FATAL: failed to read model file {}: {e}",
                model.path.display()
            );
            process::exit(1);
        }
    };
    let model_data = match parse_nam_json(&json_data) {
        Ok(d) => d,
        Err(e) => {
            eprintln!(
                "pgo_workload: FATAL: failed to parse model JSON {}: {e}",
                model.path.display()
            );
            process::exit(1);
        }
    };

    let build_prewarmed = |channel: &str| -> Box<StaticModel> {
        match build_model(&model_data) {
            Ok(mut m) => {
                m.prewarm(2048);
                m
            }
            Err(e) => {
                eprintln!(
                    "pgo_workload: FATAL: failed to build model {channel} for {}: {e}",
                    model.path.display()
                );
                process::exit(1);
            }
        }
    };
    let opt_model_l = Some(build_prewarmed("L"));
    let opt_model_r = Some(build_prewarmed("R"));
    let model_sr = effective_model_sample_rate(
        opt_model_l.as_deref().expect("model L is built above"),
        model_data.sample_rate,
    );
    (opt_model_l, opt_model_r, model_sr)
}

fn record_cell_progress(
    receipt: &mut WorkloadReceipt,
    progress: &mut ProgressReport,
    topo_label: &'static str,
    cfg: &CellConfig,
    rec_label: &'static str,
    gate_label: &'static str,
    cell: CellProgress,
) {
    Coverage::bump(
        &mut receipt.coverage.rates,
        &cfg.rate.to_string(),
        cell.blocks,
    );
    Coverage::bump(
        &mut receipt.coverage.quantums,
        &cfg.quantum.to_string(),
        cell.blocks,
    );
    Coverage::bump(&mut receipt.coverage.topologies, topo_label, cell.blocks);
    Coverage::bump(&mut receipt.coverage.oversampling, cfg.os_mode, cell.blocks);
    Coverage::bump(
        &mut receipt.coverage.cabsim,
        if cfg.cabsim_ir { "ir" } else { "bypass" },
        cell.blocks,
    );
    Coverage::bump(&mut receipt.coverage.recording, rec_label, cell.blocks);
    Coverage::bump(&mut receipt.coverage.gate, gate_label, cell.blocks);

    let tighten_min = |slot: &mut u64, v: u64| {
        *slot = (*slot).min(v);
    };
    let tighten_group = |slot: &mut u64, v: u64| {
        if *slot == 0 || v < *slot {
            *slot = v;
        }
    };
    tighten_min(
        progress
            .min_blocks_per_topology
            .get_mut(topo_label)
            .expect("min blocks bucket"),
        cell.blocks,
    );
    tighten_min(
        progress
            .min_frames_per_topology
            .get_mut(topo_label)
            .expect("min frames bucket"),
        cell.frames,
    );
    tighten_group(
        progress
            .groups
            .get_mut("resampler")
            .expect("resampler")
            .min_frames_per_topology
            .get_mut(topo_label)
            .expect("resampler bucket"),
        cell.resampler_frames,
    );
    tighten_group(
        progress
            .groups
            .get_mut("inference")
            .expect("inference")
            .min_frames_per_topology
            .get_mut(topo_label)
            .expect("inference bucket"),
        cell.frames,
    );
    tighten_group(
        progress
            .groups
            .get_mut("bridge")
            .expect("bridge")
            .min_frames_per_topology
            .get_mut(topo_label)
            .expect("bridge bucket"),
        cell.bridge_frames,
    );
    for (group, frames) in [
        ("oversample", cell.oversample_frames),
        ("cabsim", cell.cabsim_frames),
        ("recording", cell.recording_frames),
    ] {
        if frames > 0 {
            tighten_group(
                progress
                    .groups
                    .get_mut(group)
                    .expect(group)
                    .min_frames_per_topology
                    .get_mut(topo_label)
                    .expect("group bucket"),
                frames,
            );
        }
    }

    receipt.cells.push(CellRecord {
        rate: cfg.rate,
        quantum: cfg.quantum,
        topology: topo_label,
        os_mode: cfg.os_mode,
        cabsim_ir: cfg.cabsim_ir,
        recording: cfg.recording,
        gate: cfg.gate,
        progress: cell,
    });
}

fn validate_global_gates(
    receipt: &WorkloadReceipt,
    record_arg: RecordArg,
    gate_arg: GateArg,
) -> Vec<String> {
    let mut failures: Vec<String> = Vec::new();
    for topology in [TOPOLOGY_WAVENET_A1, TOPOLOGY_WAVENET_A2, TOPOLOGY_LSTM] {
        let blocks = receipt
            .coverage
            .topologies
            .get(topology)
            .copied()
            .unwrap_or(0);
        if blocks == 0 {
            failures.push(format!("topology '{topology}' was not profiled"));
        }
        if receipt
            .progress
            .min_frames_per_topology
            .get(topology)
            .copied()
            .unwrap_or(0)
            == 0
        {
            failures.push(format!("topology '{topology}' advanced 0 frames"));
        }
        for group in ["resampler", "inference", "oversample", "cabsim", "bridge"] {
            let min = receipt
                .progress
                .groups
                .get(group)
                .and_then(|g| g.min_frames_per_topology.get(topology))
                .copied()
                .unwrap_or(0);
            if min == 0 {
                failures.push(format!(
                    "DSP group '{group}' advanced 0 frames for topology '{topology}'"
                ));
            }
        }
        // The recording group only applies when recording cells ran in this
        // invocation (`--record` or the default both halves).
        if record_arg != RecordArg::No {
            let min = receipt
                .progress
                .groups
                .get("recording")
                .and_then(|g| g.min_frames_per_topology.get(topology))
                .copied()
                .unwrap_or(0);
            if min == 0 {
                failures.push(format!(
                    "DSP group 'recording' advanced 0 frames for topology '{topology}'"
                ));
            }
        }
    }
    let required_recording: &[&str] = match record_arg {
        RecordArg::No => &[REC_NO],
        RecordArg::Yes => &[REC_YES],
        RecordArg::Both => &[REC_NO, REC_YES],
    };
    let required_gate: &[&str] = match gate_arg {
        GateArg::Off => &[GATE_OFF],
        GateArg::On => &[GATE_ON],
        GateArg::Both => &[GATE_ON, GATE_OFF],
    };
    for (dim, required) in [
        ("rates", &["44100", "48000", "96000"] as &[&str]),
        (
            "quantums",
            &["32", "64", "128", "256", "512", "1024"] as &[&str],
        ),
        ("oversampling", &[MODE_OFF, MODE_2X, MODE_4X] as &[&str]),
        ("cabsim", &["ir", "bypass"] as &[&str]),
        ("recording", required_recording),
        ("gate", required_gate),
    ] {
        let counts = match dim {
            "rates" => &receipt.coverage.rates,
            "quantums" => &receipt.coverage.quantums,
            "oversampling" => &receipt.coverage.oversampling,
            "cabsim" => &receipt.coverage.cabsim,
            "recording" => &receipt.coverage.recording,
            "gate" => &receipt.coverage.gate,
            _ => unreachable!("dim {dim}"),
        };
        for value in required {
            let count = counts.get(*value).copied().unwrap_or(0);
            if count == 0 {
                failures.push(format!(
                    "matrix dimension '{dim}' value '{value}' was not exercised"
                ));
            }
        }
    }
    failures
}

fn main() {
    let cli = parse_cli();
    let models = resolve_workload_models();
    eprintln!(
        "pgo_workload: found {} models for multi-topological PGO profiling",
        models.len()
    );
    for (i, model) in models.iter().enumerate() {
        eprintln!(
            "  [{}] {} (topology={})",
            i + 1,
            model.path.display(),
            model.topology.label()
        );
    }

    let recording_modes: &[(&str, bool, f64)] = match cli.record {
        RecordArg::No => &[(REC_NO, false, 1.0)],
        RecordArg::Yes => &[(REC_YES, true, 1.0)],
        RecordArg::Both => &[
            (REC_NO, false, RECORDING_NO_WEIGHT),
            (REC_YES, true, RECORDING_YES_WEIGHT),
        ],
    };

    let gate_modes: &[(&str, bool, f64)] = match cli.gate {
        GateArg::Off => &[(GATE_OFF, false, 1.0)],
        GateArg::On => &[(GATE_ON, true, 1.0)],
        GateArg::Both => &[
            (GATE_ON, true, GATE_ON_WEIGHT),
            (GATE_OFF, false, GATE_OFF_WEIGHT),
        ],
    };

    eprintln!(
        "pgo_workload: matrix={} rates × {} quantums × {} os × 2 cabsim × {} recording × {} gate → {} cells/model",
        RATES_HZ.len(),
        QUANTUMS.len(),
        OS_WEIGHTS.len(),
        recording_modes.len(),
        gate_modes.len(),
        RATES_HZ.len()
            * QUANTUMS.len()
            * OS_WEIGHTS.len()
            * 2
            * recording_modes.len()
            * gate_modes.len()
    );

    neural_amp_modeler_rs::dsp::pipeline::DISABLE_GATE
        .store(false, std::sync::atomic::Ordering::Relaxed);

    let ir_path = resolve_ir_path();

    let mut receipt = WorkloadReceipt::new();
    receipt.ir = ir_path.display().to_string();
    receipt.gate_disabled = false;

    // Uniform per-model weight keeps every topology far above the mandatory
    // block gate regardless of NAM_MODEL/fallback additions.
    let model_weight = 1.0 / models.len() as f64;
    let mut progress = init_progress_report(&models);
    let mut total_frames: u64 = 0;
    let mut cabsim_total_frames: u64 = 0;

    for (idx, model) in models.iter().enumerate() {
        let topo_label: &'static str = model.topology.label();
        eprintln!(
            "\npgo_workload: [{}/{}] processing model {} (topology {})",
            idx + 1,
            models.len(),
            model.path.display(),
            topo_label
        );

        let (mut opt_model_l, mut opt_model_r, model_sr) = load_model_pair(model);
        let stress_signal = generate_stress_signal_v2_default(model_sr);
        // Phase-shifted right channel keeps the stereo (decorrelated) detection
        // open so the CabSim pair actually convolves both channels every block.
        let stereo_offset = if (model_sr as usize).is_multiple_of(stress_signal.len()) {
            1
        } else {
            model_sr as usize % stress_signal.len()
        };

        for &(rec_label, rec_on, rec_weight) in recording_modes {
            for &(gate_label, gate_on, gate_weight) in gate_modes {
                for (ri, &rate) in RATES_HZ.iter().enumerate() {
                    for (qi, &quantum) in QUANTUMS.iter().enumerate() {
                        for &(os_mode, os_weight) in &OS_WEIGHTS {
                            for &(cabsim_ir, cabsim_weight) in
                                &[(true, CABSIM_IR_WEIGHT), (false, CABSIM_BYPASS_WEIGHT)]
                            {
                                let cell_seconds = cli.seconds
                                    * model_weight
                                    * RATE_WEIGHTS[ri]
                                    * QUANTUM_WEIGHTS[qi]
                                    * os_weight
                                    * cabsim_weight
                                    * rec_weight
                                    * gate_weight;
                                let blocks = (((rate as f64 * cell_seconds) / quantum as f64)
                                    .round() as u64)
                                    .max(cli.min_blocks);

                                let cfg = CellConfig {
                                    rate,
                                    quantum,
                                    os_mode,
                                    cabsim_ir,
                                    recording: rec_on,
                                    gate: gate_on,
                                    blocks,
                                };

                                eprintln!(
                                    "  cell: {rate} Hz / {quantum} fr / os={os_mode} / cabsim={} / rec={rec_label} / gate={gate_label} → {blocks} blocks ({cell_seconds:.3}s)",
                                    if cabsim_ir { "ir" } else { "bypass" }
                                );

                                let cell = run_cell(
                                    &mut opt_model_l,
                                    &mut opt_model_r,
                                    model_sr,
                                    &stress_signal,
                                    stereo_offset,
                                    &cfg,
                                    &ir_path,
                                );

                                // Fail-closed per-cell gate: the pipeline must have
                                // advanced real frames on every cell (with CabSim
                                // attached, `n_pw` is the post-resampler count).
                                if cell.blocks == 0 || cell.frames == 0 {
                                    eprintln!(
                                        "pgo_workload: FATAL: cell {rate}/{quantum}/{os_mode}/{}/{rec_label}/{gate_label} advanced 0 frames.",
                                        if cabsim_ir { "ir" } else { "bypass" }
                                    );
                                    process::exit(1);
                                }
                                if rec_on && cell.recording_accepted != cell.blocks {
                                    eprintln!(
                                        "pgo_workload: FATAL: recording cell accepted {} of {} blocks (overruns={}).",
                                        cell.recording_accepted,
                                        cell.blocks,
                                        cell.recording_overruns
                                    );
                                    process::exit(1);
                                }

                                total_frames += cell.frames;
                                if cabsim_ir {
                                    cabsim_total_frames += cell.cabsim_frames;
                                }

                                record_cell_progress(
                                    &mut receipt,
                                    &mut progress,
                                    topo_label,
                                    &cfg,
                                    rec_label,
                                    gate_label,
                                    cell,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    progress.total_frames = total_frames;
    progress.total_samples = total_frames.saturating_mul(2);
    receipt.progress = progress;
    receipt.cabsim_total_frames = cabsim_total_frames;

    let failures = validate_global_gates(&receipt, cli.record, cli.gate);
    if !failures.is_empty() {
        for f in &failures {
            eprintln!("pgo_workload: FATAL: {f}");
        }
        eprintln!("pgo_workload: the PGO profile is not representative; aborting.");
        process::exit(1);
    }

    receipt.no_stage_skipped = true;
    write_receipt(&cli.receipt_path, &receipt);

    eprintln!(
        "pgo_workload: completed successfully across {} cells. \
         (topologies: {}, total frames: {}, CabSim frames: {})",
        receipt.cells.len(),
        receipt.coverage.topologies.len(),
        total_frames,
        cabsim_total_frames
    );
}
