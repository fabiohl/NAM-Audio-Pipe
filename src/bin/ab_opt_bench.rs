// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

#![cfg_attr(
    not(any(target_arch = "x86_64", target_arch = "aarch64")),
    allow(
        dead_code,
        unused_imports,
        reason = "benchmark harness uses architecture-specific counters on x86_64 and aarch64"
    )
)]

//! A/B optimization benchmark — measures the DSP hot-path envelope of the
//! **current binary** so `plain → PGO → PGO+BOLT` builds can be compared.
//!
//! # What it measures
//!
//! Runs a deterministic, fixed workload (the same cell configuration across
//! every measured binary) through the **four production stages of
//! `NAM-Audio-Pipe`** in a tight loop and retains, per run:
//!
//! * **Full Pipe cycle:** capture SPA validation
//!   (`resolve_capture_chunk_window` + `handle_spa_pair_fail_closed`) →
//!   `RtSwapHarness::run_callback` (the real
//!   `run_capture_dsp_pipeline` with `ParamSmoother`s, gate, CabSim and
//!   oversampling) → recording pool enqueue (`send_recording_audio`) →
//!   `DspBridge` playback delivery (`deliver_playback_pair_fail_closed`), at
//!   the production quantum (256 frames). The retired block-wise
//!   `capture_dsp_pipeline` and the bare `capture_dsp_pipeline_streaming`
//!   shortcut are never measured.
//! * **Per-block cycles** (serialized `RDTSC`) — min/mean/p50/p99/p999/max in
//!   cycles and nanoseconds. The **p99 and max** are the tail latency the
//!   promotion rule is judged on.
//! * **PMU counters** (via `perf_event_open`, when the kernel/paranoid level
//!   permits): `cycles`, `instructions`, **iTLB misses** and **I-cache
//!   misses**, accumulated over the whole measured window. Typed
//!   availability: an unsupported/permission-denied event is recorded as
//!   `"unavailable"` with the cause — never silently zero.
//!
//! The harness itself is compiled three ways by
//! [`utils/ab-opt-ceremony.sh`](../utils/ab-opt-ceremony.sh) (plain, PGO,
//! PGO+BOLT) and each emits a per-variant receipt; the ceremony compares them
//! and declares whether BOLT **proves** a gain over PGO (rollback:
//! PGO-ONLY is the explicit fallback when BOLT does not).
//!
//! # Running
//!
//! ```sh
//! cargo run --features testing --release --bin ab_opt_bench \
//!   -- --variant plain --runs 3 --blocks 20000
//! ```
//!
//! Receipt: `target/logs/ab-opt-receipt-<variant>.json` (+ `.txt`).
//!
//! > **Dev-environment caveat:** micro-benchmarks on a
//! > shared host are noisy. The harness truncates a warmup prefix of every run
//! > and pins to the optimal CPU (best-effort); the promotion rule still
//! > requires a reproducible gain across all runs before BOLT is announced.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use neural_amp_modeler_rs::dsp::cabsim::IrLevelPolicy;
use neural_amp_modeler_rs::dsp::cabsim::adapter::CabSimPair;
use neural_amp_modeler_rs::dsp::cabsim::loader::CabSimLoadedIr;
use neural_amp_modeler_rs::dsp::oversample::{OversampleEngine, OversampleFactor};
use neural_amp_modeler_rs::dsp::pipeline::{DspBridgeReader, MAX_RESAMP_BUF};
use neural_amp_modeler_rs::loader::dispatcher::build_model;
use neural_amp_modeler_rs::loader::nam_json::parse_nam_json;
use neural_amp_modeler_rs::models::{NamModel, StaticModel};
use neural_amp_modeler_rs::testing::stress::generate_stress_signal_v2_default;

use nam_audio_pipe::recording::{
    OVERRUN_COUNT, OVERRUN_FRAMES_COUNT, RecordingReceiver, RecordingSender,
    create_recording_transport,
};
use nam_audio_pipe::standalone::pw_host::output_pw::deliver_playback_pair_fail_closed;
use nam_audio_pipe::standalone::pw_host::{
    RtSwapHarness, handle_spa_pair_fail_closed, resolve_capture_chunk_window, send_recording_audio,
};
use nam_audio_pipe::standalone::rt_setup::affinity::select_optimal_cpu;
use nam_audio_pipe::testing::bench::{
    Stats, counter_freq_hz, cycles_to_ns, cycles_to_ns_f64, effective_model_sample_rate,
    pin_thread, rdtsc_cycles,
};
use nam_audio_pipe::testing::json::{JsonValue, kv, obj};
use pipewire::spa::sys::spa_chunk;

#[path = "ab_opt_bench/pmu.rs"]
mod pmu;

use pmu::PmcSet;

const IR_FILENAME: &str = "cabsim_ir_pgo.wav";

const DEFAULT_RECEIPT_JSON: &str = "target/logs/ab-opt-receipt.json";

const DEFAULT_RATE: u32 = 48_000;
/// Production capture quantum (PipeWire default in NAM-Audio-Pipe): the
/// bench must measure the same block size the audio thread runs at — a 64-frame
/// quantum reports a different cost envelope than the deployed 256-frame one.
const DEFAULT_QUANTUM: usize = 256;
const DEFAULT_OS: &str = "Off";
const DEFAULT_BLOCKS: u64 = 20_000;
const DEFAULT_WARMUP: u64 = 2_000;
const DEFAULT_RUNS: usize = 3;

const TOPOLOGY_WAVENET_A1: &str = "wavenet_a1";
const TOPOLOGY_WAVENET_A2: &str = "wavenet_a2";
const TOPOLOGY_LSTM: &str = "lstm";
const MODE_OFF: &str = "Off";
const MODE_2X: &str = "2x";
const MODE_4X: &str = "4x";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Topology {
    WavenetA1,
    WavenetA2,
    Lstm,
}

impl Topology {
    fn label(self) -> &'static str {
        match self {
            Self::WavenetA1 => TOPOLOGY_WAVENET_A1,
            Self::WavenetA2 => TOPOLOGY_WAVENET_A2,
            Self::Lstm => TOPOLOGY_LSTM,
        }
    }
}

/// Resolves the mandatory A1/A2/LSTM fixture set (same fail-closed resolution
/// as the PGO workload).
fn resolve_models() -> Vec<(PathBuf, Topology)> {
    let search_dirs = {
        let mut dirs = Vec::new();
        if let Ok(dir) = std::env::var("NAM_FIXTURES_DIR") {
            dirs.push(PathBuf::from(dir));
        }
        dirs.push(PathBuf::from("tests/fixtures/models"));
        dirs
    };
    let mut resolved: Vec<(PathBuf, Topology)> = Vec::new();
    for (name, topo) in [
        ("wavenet_a1_standard.nam", Topology::WavenetA1),
        ("a2_example.nam", Topology::WavenetA2),
        ("lstm.nam", Topology::Lstm),
    ] {
        let mut found = false;
        for dir in &search_dirs {
            let path = dir.join(name);
            if path.is_file() {
                resolved.push((path, topo));
                found = true;
                break;
            }
        }
        if !found {
            eprintln!("ab_opt_bench: FATAL: mandatory fixture {name} not found in {search_dirs:?}");
            std::process::exit(1);
        }
    }
    resolved
}

fn resolve_ir_path() -> PathBuf {
    for dir in [
        std::env::var("NAM_FIXTURES_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::new()),
        PathBuf::from("tests/fixtures/models"),
    ] {
        if dir.is_dir() {
            let path = dir.join(IR_FILENAME);
            if path.is_file() {
                return path;
            }
        }
    }
    eprintln!("ab_opt_bench: FATAL: mandatory CabSim IR fixture {IR_FILENAME} not found.");
    std::process::exit(1);
}

// ── DSP machinery ────────────────────────────────────────────────────────────

fn build_cabsim_pair(ir_path: &Path, target_rate: u32, block_size: usize) -> Box<CabSimPair> {
    let ir = CabSimLoadedIr::load_from_path(ir_path, target_rate, IrLevelPolicy::PeakNormalized)
        .unwrap_or_else(|e| {
            eprintln!("ab_opt_bench: FATAL: IR load failed: {e}");
            std::process::exit(1);
        });
    CabSimPair::from_loaded_ir(&ir, block_size).unwrap_or_else(|e| {
        eprintln!("ab_opt_bench: FATAL: CabSimPair init failed: {e}");
        std::process::exit(1);
    })
}

/// The DSP cell configuration the A/B harness measures (fixed across every
/// measured binary so plain → PGO → PGO+BOLT compare the same workload).
#[derive(Debug, Clone, Copy)]
struct CellCfg {
    rate: u32,
    quantum: usize,
    os: &'static str,
    cabsim_ir: bool,
}

/// Owns every buffer/transport used by the four production Pipe stages so the
/// warmup and measured loops share one preallocated, steady-state instance.
///
/// Pointers are cached as `usize` (as the production SPA contract expects) and
/// the backing `Vec`s are never resized, so they stay valid for the whole run.
struct PipeRun {
    harness: RtSwapHarness,
    bridge_reader: DspBridgeReader,
    recording_sender: RecordingSender,
    recording_receiver: RecordingReceiver,
    quantum: usize,
    max_bytes: usize,
    cap_l: Vec<f32>,
    cap_r: Vec<f32>,
    pb_l: Vec<f32>,
    pb_r: Vec<f32>,
    cap_chunk_l: spa_chunk,
    cap_chunk_r: spa_chunk,
    pb_chunk_l: spa_chunk,
    pb_chunk_r: spa_chunk,
    cap_ptr_l: usize,
    cap_ptr_r: usize,
    pb_ptr_l: usize,
    pb_ptr_r: usize,
    last_bridge_gen: u64,
}

/// Outcome of one complete four-stage cycle.
struct StageResult {
    n_pw: usize,
    capture_ok: bool,
    delivered: Option<usize>,
}

impl PipeRun {
    /// Executes one complete production cycle:
    /// `capture SPA validate → run_callback (DSP) → recording enqueue → playback
    /// delivery`. No allocation and no logging occur in this function.
    fn step(&mut self) -> StageResult {
        // Stage 1: capture SPA validation (production fail-closed contract).
        let cap_chunk_l_ptr = &raw mut self.cap_chunk_l;
        let cap_chunk_r_ptr = &raw mut self.cap_chunk_r;
        let rt_status = self.harness.rt_status();
        let win_l = resolve_capture_chunk_window(
            cap_chunk_l_ptr,
            self.cap_ptr_l,
            self.max_bytes,
            self.cap_ptr_r,
            self.max_bytes,
            rt_status,
        );
        let win_r = resolve_capture_chunk_window(
            cap_chunk_r_ptr,
            self.cap_ptr_l,
            self.max_bytes,
            self.cap_ptr_r,
            self.max_bytes,
            rt_status,
        );
        let capture_ok = if let (Some((off_l, sz_l)), Some((off_r, sz_r))) = (win_l, win_r) {
            handle_spa_pair_fail_closed(
                self.cap_ptr_l,
                self.max_bytes,
                cap_chunk_l_ptr,
                off_l,
                sz_l,
                self.cap_ptr_r,
                self.max_bytes,
                cap_chunk_r_ptr,
                off_r,
                sz_r,
                rt_status,
            )
            .is_some()
        } else {
            false
        };

        // Stage 2: real DSP callback (prologue drains + run_capture_dsp_pipeline).
        let n_pw = self
            .harness
            .run_callback(&mut self.cap_l, &mut self.cap_r, self.quantum);

        // Stage 3: recording pool enqueue (real SPSC transport).
        send_recording_audio(
            &mut self.recording_sender,
            n_pw,
            &self.cap_l,
            &self.cap_r,
            None,
        );

        // Stage 4: DspBridge playback delivery through the SPA fail-closed path.
        let pb_chunk_l_ptr = &raw mut self.pb_chunk_l;
        let pb_chunk_r_ptr = &raw mut self.pb_chunk_r;
        let (pb_ptr_l, pb_ptr_r, max_bytes) = (self.pb_ptr_l, self.pb_ptr_r, self.max_bytes);
        let rt_status = self.harness.rt_status();
        let delivered = self
            .bridge_reader
            .read_block(&mut self.last_bridge_gen, |src_l, src_r| {
                let n_bytes = std::mem::size_of_val(src_l);
                // SAFETY: the playback pointers/chunks are the live preallocated
                // buffers of this run; the fail-closed helper validates the pair
                // before forming any slice.
                unsafe {
                    deliver_playback_pair_fail_closed(
                        pb_ptr_l,
                        max_bytes,
                        pb_chunk_l_ptr,
                        pb_ptr_r,
                        max_bytes,
                        pb_chunk_r_ptr,
                        src_l.as_ptr(),
                        src_r.as_ptr(),
                        n_bytes,
                        rt_status,
                    )
                }
            })
            .flatten();

        StageResult {
            n_pw,
            capture_ok,
            delivered,
        }
    }

    /// Returns every recording slot to the pool **outside** the timed window.
    /// Without this recycling `POOL_CAPACITY = 256` saturates and every later
    /// block degrades into a pure overrun counter increment.
    fn recycle_recording(&mut self) {
        while let Some(in_flight) = self.recording_receiver.pool_consumer_mut().try_pop() {
            let _ = in_flight.release();
        }
    }
}

/// Fills `cap_l`/`cap_r` with the deterministic stress signal, keeping the two
/// channels distinct (`stereo_offset > 0`) so the pipeline never collapses to
/// mono during PGO/BOLT profile collection.
fn fill_capture(
    cap_l: &mut [f32],
    cap_r: &mut [f32],
    signal: &[f32],
    signal_offset: &mut usize,
    stereo_offset: usize,
) {
    for j in 0..cap_l.len() {
        let idx = (*signal_offset + j) % signal.len();
        cap_l[j] = signal[idx];
        cap_r[j] = signal[(idx + stereo_offset) % signal.len()];
    }
    *signal_offset = (*signal_offset + cap_l.len()) % signal.len();
}

/// Runs `blocks` complete four-stage Pipe cycles for one `CellCfg`, returning
/// the per-block serialized cycle counts.
///
/// Only the block loop is timed; the one-time machinery construction is outside
/// the measured window (it would pollute the tail-latency envelope). Warmup and
/// measurement run on the SAME harness instance: `warmup` blocks prime the
/// models/cab/OS swaps and caches, then PMU counters are reset/enabled and the
/// remaining `blocks` are measured directly on the warmed pipeline.
fn run_measured(
    path: &Path,
    cfg: &CellCfg,
    warmup: u64,
    blocks: u64,
    ir_path: &Path,
    mut pmcs: Option<&mut PmcSet>,
) -> (Vec<u64>, u64) {
    let rate = cfg.rate;
    let quantum = cfg.quantum;
    let os_mode = cfg.os;
    let cabsim_ir = cfg.cabsim_ir;
    let json = std::fs::read_to_string(path).unwrap_or_else(|e| {
        eprintln!("ab_opt_bench: FATAL: cannot read {path:?}: {e}");
        std::process::exit(1);
    });
    let model_data = parse_nam_json(&json).unwrap_or_else(|e| {
        eprintln!("ab_opt_bench: FATAL: cannot parse {path:?}: {e}");
        std::process::exit(1);
    });
    let model_l: Box<StaticModel> = match build_model(&model_data) {
        Ok(mut m) => {
            m.prewarm(2048);
            m
        }
        Err(e) => {
            eprintln!("ab_opt_bench: FATAL: model L build failed: {e}");
            std::process::exit(1);
        }
    };
    let model_r: Box<StaticModel> = match build_model(&model_data) {
        Ok(mut m) => {
            m.prewarm(2048);
            m
        }
        Err(e) => {
            eprintln!("ab_opt_bench: FATAL: model R build failed: {e}");
            std::process::exit(1);
        }
    };
    let model_sr = effective_model_sample_rate(&model_l, model_data.sample_rate);
    let target_rate = model_sr.max(rate);

    let os_factor = match os_mode {
        MODE_OFF => OversampleFactor::Off,
        MODE_2X => OversampleFactor::X2,
        MODE_4X => OversampleFactor::X4,
        other => {
            eprintln!("ab_opt_bench: FATAL: unknown oversampling mode {other:?}");
            std::process::exit(1);
        }
    };

    // `RtSwapHarness` is the exact production swap-stress harness: it owns the
    // SPSC drains, `CaptureState`, `ParamSmoother`s, gate and `DspBridge`.
    let mut harness = RtSwapHarness::new(rate, model_sr).unwrap_or_else(|e| {
        eprintln!("ab_opt_bench: FATAL: RtSwapHarness init failed ({rate}→{model_sr}): {e}");
        std::process::exit(1);
    });
    harness.push_load_model(Some(model_l), Some(model_r), 1.0, 1.0, model_sr);
    if cabsim_ir {
        harness.push_cabsim(Some(build_cabsim_pair(ir_path, target_rate, quantum)));
    }
    if os_factor != OversampleFactor::Off {
        harness.push_os_pair(new_os(os_factor), new_os(os_factor));
    }

    let bridge_reader = harness.bridge_reader();
    let (recording_sender, recording_receiver) = create_recording_transport();

    let n_bytes = quantum * std::mem::size_of::<f32>();
    let max_bytes = n_bytes;
    let mut cap_l = vec![0.0f32; quantum];
    let mut cap_r = vec![0.0f32; quantum];
    let mut pb_l = vec![0.0f32; quantum];
    let mut pb_r = vec![0.0f32; quantum];

    let cap_chunk = spa_chunk {
        offset: 0,
        size: n_bytes as u32,
        stride: std::mem::size_of::<f32>() as i32,
        flags: 0,
    };

    let mut run = PipeRun {
        harness,
        bridge_reader,
        recording_sender,
        recording_receiver,
        quantum,
        max_bytes,
        cap_ptr_l: cap_l.as_mut_ptr() as usize,
        cap_ptr_r: cap_r.as_mut_ptr() as usize,
        pb_ptr_l: pb_l.as_mut_ptr() as usize,
        pb_ptr_r: pb_r.as_mut_ptr() as usize,
        cap_l,
        cap_r,
        pb_l,
        pb_r,
        cap_chunk_l: cap_chunk,
        cap_chunk_r: cap_chunk,
        pb_chunk_l: cap_chunk,
        pb_chunk_r: cap_chunk,
        last_bridge_gen: 0,
    };

    let stress_signal = generate_stress_signal_v2_default(model_sr);
    let stereo_offset = if (model_sr as usize).is_multiple_of(stress_signal.len()) {
        1
    } else {
        model_sr as usize % stress_signal.len()
    };
    let mut signal_offset: usize = 0;

    // Warmup must also install the queued model/cab/OS swaps, so never run
    // zero priming blocks even if the caller passes `--warmup 0`.
    let warmup_blocks = warmup.max(16);
    let overrun_before = OVERRUN_COUNT.load(Ordering::Relaxed);
    let overrun_frames_before = OVERRUN_FRAMES_COUNT.load(Ordering::Relaxed);

    let mut capture_failures = 0u64;
    let mut delivered_blocks = 0u64;
    let mut lr_max_diff = 0.0f32;
    let mut non_finite = false;

    for _ in 0..warmup_blocks {
        fill_capture(
            &mut run.cap_l,
            &mut run.cap_r,
            &stress_signal,
            &mut signal_offset,
            stereo_offset,
        );
        let res = run.step();
        if !res.capture_ok {
            capture_failures += 1;
        }
        if let Some(n) = res.delivered {
            delivered_blocks += 1;
            for i in 0..n {
                let (lo, ro) = (run.pb_l[i], run.pb_r[i]);
                if !lo.is_finite() || !ro.is_finite() {
                    non_finite = true;
                }
                lr_max_diff = lr_max_diff.max((lo - ro).abs());
            }
        }
        run.recycle_recording();
        run.harness.consume_gc();
    }

    if capture_failures > 0 {
        eprintln!(
            "ab_opt_bench: FATAL: {capture_failures} capture SPA validations failed during warmup"
        );
        std::process::exit(1);
    }
    if delivered_blocks == 0 {
        eprintln!("ab_opt_bench: FATAL: DspBridge delivered no playback block during warmup");
        std::process::exit(1);
    }
    if non_finite {
        eprintln!("ab_opt_bench: FATAL: non-finite samples delivered during warmup");
        std::process::exit(1);
    }
    if run.cap_l == run.cap_r {
        eprintln!("ab_opt_bench: FATAL: stereo excitation collapsed to mono (L == R)");
        std::process::exit(1);
    }

    let mut cycle_samples = Vec::with_capacity(blocks as usize);
    let mut total_frames: u64 = 0;
    let mut measured_capture_failures = 0u64;
    let mut measured_undelivered = 0u64;
    let mut measured_frame_mismatch = 0u64;

    for block in 0..blocks {
        fill_capture(
            &mut run.cap_l,
            &mut run.cap_r,
            &stress_signal,
            &mut signal_offset,
            stereo_offset,
        );

        if block == 0
            && let Some(p) = pmcs.as_mut()
        {
            p.reset();
            p.enable();
        }

        let t0 = rdtsc_cycles();
        let res = run.step();
        let t1 = rdtsc_cycles();

        // Recycle the recording slot strictly outside the timed window while
        // keeping `POOL_CAPACITY = 256` from ever saturating.
        run.recycle_recording();

        if !res.capture_ok {
            measured_capture_failures += 1;
        }
        match res.delivered {
            Some(n) => {
                if n != res.n_pw {
                    measured_frame_mismatch += 1;
                }
                total_frames += n as u64;
            }
            None => measured_undelivered += 1,
        }
        cycle_samples.push(t1 - t0);
    }

    if let Some(p) = pmcs.as_mut() {
        p.disable();
    }

    if measured_capture_failures > 0 {
        eprintln!(
            "ab_opt_bench: FATAL: {measured_capture_failures} capture SPA validations failed during measurement"
        );
        std::process::exit(1);
    }
    if measured_undelivered > 0 {
        eprintln!(
            "ab_opt_bench: FATAL: {measured_undelivered} measured blocks were not delivered to playback"
        );
        std::process::exit(1);
    }
    if measured_frame_mismatch > 0 {
        eprintln!(
            "ab_opt_bench: FATAL: {measured_frame_mismatch} measured blocks delivered a frame count different from DSP output"
        );
        std::process::exit(1);
    }

    let overrun_after = OVERRUN_COUNT.load(Ordering::Relaxed);
    let overrun_frames_after = OVERRUN_FRAMES_COUNT.load(Ordering::Relaxed);
    if overrun_after != overrun_before || overrun_frames_after != overrun_frames_before {
        eprintln!(
            "ab_opt_bench: FATAL: recording pool overrun (blocks {}→{}, frames {}→{})",
            overrun_before, overrun_after, overrun_frames_before, overrun_frames_after
        );
        std::process::exit(1);
    }

    eprintln!(
        "  {}: {} blocks, stereo_lr_max_diff={:.6e}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("<model>"),
        blocks,
        lr_max_diff
    );

    (cycle_samples, total_frames)
}

fn new_os(factor: OversampleFactor) -> OversampleEngine {
    OversampleEngine::new(factor, MAX_RESAMP_BUF).unwrap_or_else(|e| {
        eprintln!("ab_opt_bench: FATAL: OversampleEngine init failed: {e}");
        std::process::exit(1);
    })
}

// ── CLI ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TopoFilter {
    All,
    A1,
    A2,
    Lstm,
}

#[derive(Debug)]
struct Cfg {
    variant: String,
    runs: usize,
    blocks: u64,
    warmup: u64,
    rate: u32,
    quantum: usize,
    os: &'static str,
    cabsim_ir: bool,
    topology: TopoFilter,
    receipt_json: PathBuf,
    cpu: Option<usize>,
}

impl Default for Cfg {
    fn default() -> Self {
        Self {
            variant: "unset".to_string(),
            runs: DEFAULT_RUNS,
            blocks: DEFAULT_BLOCKS,
            warmup: DEFAULT_WARMUP,
            rate: DEFAULT_RATE,
            quantum: DEFAULT_QUANTUM,
            os: DEFAULT_OS,
            cabsim_ir: true,
            topology: TopoFilter::All,
            receipt_json: PathBuf::from(DEFAULT_RECEIPT_JSON),
            cpu: None,
        }
    }
}

const USAGE: &str = "usage: ab_opt_bench [--variant NAME] [--runs N] [--blocks N] [--warmup N] \
                     [--rate Hz] [--quantum N] [--oversample Off|2x|4x] [--cabsim ir|bypass] \
                     [--topology all|a1|a2|lstm] [--cpu N] [--receipt PATH]";

/// Parses the CLI arguments into a [`Cfg`].
///
/// Returns a typed usage error (never panics) so the caller can report it and
/// exit with the conventional usage status `2`. `--help`/`-h` and `--variant`
/// keep their existing behaviour.
fn parse_args_from<I: IntoIterator<Item = String>>(args: I) -> Result<Cfg, String> {
    let mut cfg = Cfg::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--variant" => {
                cfg.variant = args
                    .next()
                    .ok_or_else(|| "--variant <name> requires a value".to_string())?;
            }
            "--runs" => {
                cfg.runs = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| "--runs requires a numeric value <N>".to_string())?;
            }
            "--blocks" => {
                cfg.blocks = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| "--blocks requires a numeric value <N>".to_string())?;
            }
            "--warmup" => {
                cfg.warmup = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| "--warmup requires a numeric value <N>".to_string())?;
            }
            "--rate" => {
                cfg.rate = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| "--rate requires a numeric value <Hz>".to_string())?;
            }
            "--quantum" => {
                cfg.quantum = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or_else(|| "--quantum requires a numeric value <N>".to_string())?;
            }
            "--oversample" => {
                cfg.os = match args.next().as_deref() {
                    Some("Off") => MODE_OFF,
                    Some("2x") => MODE_2X,
                    Some("4x") => MODE_4X,
                    other => return Err(format!("--oversample must be Off|2x|4x, got {other:?}")),
                };
            }
            "--cabsim" => {
                cfg.cabsim_ir = match args.next().as_deref() {
                    Some("ir") => true,
                    Some("bypass") => false,
                    other => return Err(format!("--cabsim must be ir|bypass, got {other:?}")),
                };
            }
            "--topology" => {
                cfg.topology = match args.next().as_deref() {
                    Some("all") => TopoFilter::All,
                    Some("a1") => TopoFilter::A1,
                    Some("a2") => TopoFilter::A2,
                    Some("lstm") => TopoFilter::Lstm,
                    other => {
                        return Err(format!("--topology must be all|a1|a2|lstm, got {other:?}"));
                    }
                };
            }
            "--cpu" => {
                cfg.cpu = args.next().and_then(|v| v.parse().ok());
            }
            "--receipt" => {
                cfg.receipt_json = PathBuf::from(
                    args.next()
                        .ok_or_else(|| "--receipt <path> requires a value".to_string())?,
                );
            }
            "--help" | "-h" => {
                eprintln!("{USAGE}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if cfg.runs < 1 {
        return Err("--runs must be >= 1".to_string());
    }
    if cfg.blocks < 1000 {
        return Err("--blocks must be >= 1000".to_string());
    }
    if cfg.cpu.is_none() {
        cfg.cpu = select_optimal_cpu();
    }
    Ok(cfg)
}

/// Parses the process arguments, exiting with status `2` and the usage block on
/// a malformed invocation (never panicking on bad argv).
fn parse_args() -> Cfg {
    match parse_args_from(std::env::args().skip(1)) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("ab_opt_bench: {msg}");
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

// ── Main ────────────────────────────────────────────────────────────────────

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn main() -> ExitCode {
    neural_amp_modeler_rs::dsp::pipeline::DISABLE_GATE
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let cfg = parse_args();
    if let Err(e) = pin_thread(cfg.cpu) {
        eprintln!("ab_opt_bench: FATAL: {e}");
        return ExitCode::FAILURE;
    }
    let freq_hz = counter_freq_hz();
    let freq = freq_hz / 1_000_000;
    let models = resolve_models();
    let ir_path = resolve_ir_path();

    let scope: Vec<&(PathBuf, Topology)> = models
        .iter()
        .filter(|(_, t)| match cfg.topology {
            TopoFilter::All => true,
            TopoFilter::A1 => *t == Topology::WavenetA1,
            TopoFilter::A2 => *t == Topology::WavenetA2,
            TopoFilter::Lstm => *t == Topology::Lstm,
        })
        .collect();
    if scope.is_empty() {
        eprintln!("ab_opt_bench: FATAL: no topology in scope");
        return ExitCode::FAILURE;
    }

    eprintln!(
        "NAM A/B opt bench — variant={} runs={} blocks={} quantum={} rate={} os={} cabsim={} freq={:.3} GHz",
        cfg.variant,
        cfg.runs,
        cfg.blocks,
        cfg.quantum,
        cfg.rate,
        cfg.os,
        if cfg.cabsim_ir { "ir" } else { "bypass" },
        freq as f64 / 1000.0
    );
    if let Some(c) = cfg.cpu {
        eprintln!("  cpu = {c}");
    }

    let mut pmcs = PmcSet::open();
    let mut jsonl_lines: Vec<JsonValue> = Vec::new();
    let mut txt = String::new();
    txt.push_str(&format!(
        "NAM-Audio-Pipe A/B optimization bench\n\
         =====================================\n\
         variant={} runs={} blocks={} quantum={} rate={} os={} cabsim={}\n",
        cfg.variant,
        cfg.runs,
        cfg.blocks,
        cfg.quantum,
        cfg.rate,
        cfg.os,
        if cfg.cabsim_ir { "ir" } else { "bypass" }
    ));

    let cell_cfg = CellCfg {
        rate: cfg.rate,
        quantum: cfg.quantum,
        os: cfg.os,
        cabsim_ir: cfg.cabsim_ir,
    };

    for (path, topo) in &scope {
        for run in 0..cfg.runs {
            pmcs.reset();
            // Single-instance warmup and measurement: warmup runs on the same instance
            // without latency recording or PMU counting. When warmup completes, PMU counters
            // are enabled and measured blocks are recorded on the primed pipeline.
            let (cycles, total_frames) = run_measured(
                path,
                &cell_cfg,
                cfg.warmup,
                cfg.blocks,
                &ir_path,
                Some(&mut pmcs),
            );
            let counts = pmcs.counts();
            let st = Stats::of(cycles);
            let to_ns = |c: u64| cycles_to_ns(c, freq_hz);

            let mut run_obj = vec![
                kv("event", JsonValue::Str("run".into())),
                kv("variant", JsonValue::Str(cfg.variant.clone())),
                kv("topology", JsonValue::Str(topo.label().into())),
                kv("run", JsonValue::Int(run as u64 + 1)),
                kv("blocks", JsonValue::Int(cfg.blocks)),
                kv("frames_processed", JsonValue::Int(total_frames)),
                kv(
                    "cycles",
                    obj(vec![
                        kv("min", JsonValue::Int(st.min)),
                        kv("mean", JsonValue::Num(st.mean)),
                        kv("p50", JsonValue::Int(st.p50)),
                        kv("p99", JsonValue::Int(st.p99)),
                        kv("p999", JsonValue::Int(st.p999)),
                        kv("max", JsonValue::Int(st.max)),
                    ]),
                ),
                kv(
                    "tail_latency_ns",
                    obj(vec![
                        kv("p99", JsonValue::Int(to_ns(st.p99))),
                        kv("p999", JsonValue::Int(to_ns(st.p999))),
                        kv("max", JsonValue::Int(to_ns(st.max))),
                        kv("mean", JsonValue::Num(cycles_to_ns_f64(st.mean, freq_hz))),
                    ]),
                ),
                kv(
                    "pmu",
                    obj(vec![
                        kv(
                            "cycles",
                            JsonValue::Int(counts.get("cycles").copied().unwrap_or(0)),
                        ),
                        kv(
                            "instructions",
                            JsonValue::Int(counts.get("instructions").copied().unwrap_or(0)),
                        ),
                        kv(
                            "itlb_misses",
                            JsonValue::Int(counts.get("itlb_misses").copied().unwrap_or(0)),
                        ),
                        kv(
                            "icache_misses",
                            JsonValue::Int(counts.get("icache_misses").copied().unwrap_or(0)),
                        ),
                    ]),
                ),
            ];

            let avail = pmcs.availability();
            run_obj.push(kv(
                "pmu_availability",
                obj(avail
                    .into_iter()
                    .map(|(name, reason)| {
                        kv(
                            &name,
                            if let Some(r) = reason {
                                JsonValue::Str(format!("unavailable: {r}"))
                            } else {
                                JsonValue::Str("ok".into())
                            },
                        )
                    })
                    .collect()),
            ));

            jsonl_lines.push(obj(run_obj));

            txt.push_str(&format!(
                "  run {} {}: p99={} cyc ({} ns), max={} cyc ({} ns), mean={:.0} cyc | cycles={} instr={} itlb={} icache={}\n",
                topo.label(),
                run + 1,
                st.p99,
                to_ns(st.p99),
                st.max,
                to_ns(st.max),
                st.mean,
                counts.get("cycles").copied().unwrap_or(0),
                counts.get("instructions").copied().unwrap_or(0),
                counts.get("itlb_misses").copied().unwrap_or(0),
                counts.get("icache_misses").copied().unwrap_or(0),
            ));
        }
    }

    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut header = vec![
        kv("event", JsonValue::Str("header".into())),
        kv("suite", JsonValue::Str("ab-opt".into())),
        kv("variant", JsonValue::Str(cfg.variant.clone())),
        kv("runs", JsonValue::Int(cfg.runs as u64)),
        kv("blocks", JsonValue::Int(cfg.blocks)),
        kv("rate_hz", JsonValue::Int(cfg.rate as u64)),
        kv("quantum", JsonValue::Int(cfg.quantum as u64)),
        kv("oversample", JsonValue::Str(cfg.os.into())),
        kv(
            "cabsim",
            JsonValue::Str(if cfg.cabsim_ir { "ir" } else { "bypass" }.into()),
        ),
        kv(
            "tsc_ghz",
            JsonValue::Str(format!("{:.3}", freq as f64 / 1000.0)),
        ),
        kv("ts", JsonValue::Int(started)),
    ];
    if let Ok(s) = std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid") {
        header.push(kv("perf_event_paranoid", JsonValue::Str(s.trim().into())));
    }
    if let Ok(s) = std::fs::read_to_string("/proc/loadavg") {
        header.push(kv("loadavg", JsonValue::Str(s.trim().into())));
    }

    let mut jsonl = String::new();
    jsonl.push_str(&obj(header).to_json_string());
    jsonl.push('\n');
    for line in &jsonl_lines {
        jsonl.push_str(&line.to_json_string());
        jsonl.push('\n');
    }

    if let Some(dir) = cfg.receipt_json.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&cfg.receipt_json, &jsonl) {
        eprintln!(
            "error: cannot write receipt {}: {e}",
            cfg.receipt_json.display()
        );
        return ExitCode::FAILURE;
    }
    let txt_path = cfg.receipt_json.with_extension("txt");
    let _ = std::fs::write(&txt_path, &txt);
    eprintln!("receipt: {}", cfg.receipt_json.display());
    eprintln!("verdict retained for the ceremony comparison (plain → PGO → PGO+BOLT)");
    ExitCode::SUCCESS
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn main() -> ExitCode {
    eprintln!(
        "GAP: ab_opt_bench is supported only on x86_64 and aarch64 (cycle counter and PMU unavailable on this architecture)"
    );
    println!("GAP ab_opt_bench_unsupported_arch");
    ExitCode::from(10u8)
}
