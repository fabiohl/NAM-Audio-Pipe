// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Four-stage production cycle runner for `ab_opt_bench`.

use std::path::Path;
use std::sync::atomic::Ordering;

use nam_audio_pipe::recording::{
    OVERRUN_COUNT, OVERRUN_FRAMES_COUNT, RecordingReceiver, RecordingSender,
    create_recording_transport,
};
use nam_audio_pipe::standalone::pw_host::output_pw::deliver_playback_pair_fail_closed;
use nam_audio_pipe::standalone::pw_host::{
    RtSwapHarness, handle_spa_pair_fail_closed, resolve_capture_chunk_window, send_recording_audio,
};
use nam_audio_pipe::testing::bench::{effective_model_sample_rate, rdtsc_cycles};
use neural_amp_modeler_rs::dsp::cabsim::IrLevelPolicy;
use neural_amp_modeler_rs::dsp::cabsim::adapter::CabSimPair;
use neural_amp_modeler_rs::dsp::cabsim::loader::CabSimLoadedIr;
use neural_amp_modeler_rs::dsp::oversample::{OversampleEngine, OversampleFactor};
use neural_amp_modeler_rs::dsp::pipeline::{DspBridgeReader, MAX_RESAMP_BUF};
use neural_amp_modeler_rs::loader::dispatcher::build_model;
use neural_amp_modeler_rs::loader::nam_json::parse_nam_json;
use neural_amp_modeler_rs::models::{NamModel, StaticModel};
use neural_amp_modeler_rs::testing::stress::generate_stress_signal_v2_default;
use pipewire::spa::sys::spa_chunk;

use super::pmu::PmcSet;
use super::{MODE_2X, MODE_4X, MODE_OFF};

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

fn new_os(factor: OversampleFactor) -> OversampleEngine {
    OversampleEngine::new(factor, MAX_RESAMP_BUF).unwrap_or_else(|e| {
        eprintln!("ab_opt_bench: FATAL: OversampleEngine init failed: {e}");
        std::process::exit(1);
    })
}

/// The DSP cell configuration the A/B harness measures (fixed across every
/// measured binary so plain → PGO → PGO+BOLT compare the same workload).
#[derive(Debug, Clone, Copy)]
pub(super) struct CellCfg {
    pub rate: u32,
    pub quantum: usize,
    pub os: &'static str,
    pub cabsim_ir: bool,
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
        // SAFETY: `self.cap_chunk_*` and `self.cap_ptr_*` point to live owned buffers of `self`.
        let win_l = unsafe {
            resolve_capture_chunk_window(
                cap_chunk_l_ptr,
                self.cap_ptr_l,
                self.max_bytes,
                self.cap_ptr_r,
                self.max_bytes,
                rt_status,
            )
        };
        // SAFETY: same live owned buffers of `self`.
        let win_r = unsafe {
            resolve_capture_chunk_window(
                cap_chunk_r_ptr,
                self.cap_ptr_l,
                self.max_bytes,
                self.cap_ptr_r,
                self.max_bytes,
                rt_status,
            )
        };
        let capture_ok = if let (Some((off_l, sz_l)), Some((off_r, sz_r))) = (win_l, win_r) {
            // SAFETY: same live owned buffers of `self`.
            unsafe {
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
            }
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
pub(super) fn run_measured(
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
    let build_prewarmed = |channel: &str| -> Box<StaticModel> {
        match build_model(&model_data) {
            Ok(mut m) => {
                m.prewarm(2048);
                m
            }
            Err(e) => {
                eprintln!("ab_opt_bench: FATAL: model {channel} build failed: {e}");
                std::process::exit(1);
            }
        }
    };
    let model_l = build_prewarmed("L");
    let model_r = build_prewarmed("R");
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

    let lr_max_diff = run_warmup(
        &mut run,
        warmup_blocks,
        &stress_signal,
        &mut signal_offset,
        stereo_offset,
    );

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

fn run_warmup(
    run: &mut PipeRun,
    warmup_blocks: u64,
    stress_signal: &[f32],
    signal_offset: &mut usize,
    stereo_offset: usize,
) -> f32 {
    let mut capture_failures = 0u64;
    let mut delivered_blocks = 0u64;
    let mut lr_max_diff = 0.0f32;
    let mut non_finite = false;

    for _ in 0..warmup_blocks {
        fill_capture(
            &mut run.cap_l,
            &mut run.cap_r,
            stress_signal,
            signal_offset,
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

    lr_max_diff
}
