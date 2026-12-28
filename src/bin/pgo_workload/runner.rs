// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Per-cell DSP pipeline execution and production recording helper for `pgo_workload`.

use std::path::Path;
use std::process;

use nam_audio_pipe::recording::transport::{RecordingReceiver, RecordingSender};
use neural_amp_modeler_rs::common::params::AdaptiveComputeMode;
use neural_amp_modeler_rs::common::spsc::RtStatusFlags;
use neural_amp_modeler_rs::dsp::adaptive::AdaptiveCompute;
use neural_amp_modeler_rs::dsp::cabsim::IrLevelPolicy;
use neural_amp_modeler_rs::dsp::cabsim::adapter::CabSimPair;
use neural_amp_modeler_rs::dsp::cabsim::loader::CabSimLoadedIr;
use neural_amp_modeler_rs::dsp::gate::{DynamicHysteresis, GateParams};
use neural_amp_modeler_rs::dsp::oversample::{OversampleEngine, OversampleFactor};
use neural_amp_modeler_rs::dsp::pipeline::{
    DspBridge, DspBridgeReader, DspBridgeWriter, DspPipelineContext, MAX_RESAMP_BUF,
    StreamingDspBuffers, capture_dsp_pipeline_streaming,
};
use neural_amp_modeler_rs::dsp::resampler::NamResampler;
use neural_amp_modeler_rs::dsp::resampling::StreamingResampleBuffer;
use neural_amp_modeler_rs::models::StaticModel;

use super::receipt::{MODE_2X, MODE_4X, MODE_OFF};

/// The `--record` halves of the matrix push every processed block through the
/// production recording transport. The consumer side is drained synchronously
/// on the same thread so the pool never exhausts (no artificial overruns) and
/// both the producer (`try_acquire`/`fill_planar`/`publish`) and consumer
/// (`try_pop`/`release`) instruction streams appear in the profile.
struct RecordingPipe {
    sender: RecordingSender,
    receiver: RecordingReceiver,
    accepted: u64,
    overruns: u64,
    frames: u64,
}

impl RecordingPipe {
    fn new() -> Self {
        let (sender, receiver) = nam_audio_pipe::recording::transport::create_recording_transport();
        Self {
            sender,
            receiver,
            accepted: 0,
            overruns: 0,
            frames: 0,
        }
    }

    /// Pushes the post-pipeline output frames (the exact buffers the production
    /// `send_recording_audio` records — `resamp_out_l/r[..n_pw]`), then drains
    /// one block synchronously.
    fn push(&mut self, out_l: &[f32], out_r: &[f32], n_pw: usize) {
        if n_pw == 0 {
            return;
        }
        if self.sender.try_push_audio(&out_l[..n_pw], &out_r[..n_pw]) {
            self.accepted += 1;
            self.frames += n_pw as u64;
        } else {
            self.overruns += 1;
        }
        self.drain_one();
    }

    /// Drains exactly one published block (or control barrier) so the pool
    /// stays available. The worker's exactly-once release path is exercised.
    fn drain_one(&mut self) {
        if let Some(in_flight) = self.receiver.pool_consumer_mut().try_pop() {
            let _ = in_flight.release();
        }
    }

    fn finish(&mut self) {
        // Push the terminal token, then drop the producer half so the
        // abandoned+drained terminal condition arms (production semantics).
        // The pool channels can then be drained integrally.
        let _ = self.sender.try_push_stream_stop();
        self.sender = RecordingSender::none();
        loop {
            if self.receiver.control_consumer_mut().pop().is_ok() {
                continue;
            }
            if let Some(in_flight) = self.receiver.pool_consumer_mut().try_pop() {
                let _ = in_flight.release();
                continue;
            }
            if self.receiver.is_fully_drained() {
                break;
            }
            std::hint::spin_loop();
        }
    }
}

/// One cell of the coverage matrix.
#[derive(Debug, Clone, Copy)]
pub(super) struct CellConfig {
    pub rate: u32,
    pub quantum: usize,
    pub os_mode: &'static str,
    pub cabsim_ir: bool,
    pub recording: bool,
    pub gate: bool,
    pub blocks: u64,
}

/// Progress advanced through each DSP group during one cell.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CellProgress {
    pub blocks: u64,
    /// Pipeline output frames (`n_pw`) summed over all blocks (post-resampler).
    pub frames: u64,
    /// Input frames advanced through the resampler (`blocks × quantum`).
    pub resampler_frames: u64,
    /// Frames advanced through the oversample engine (2×/4× cells only).
    pub oversample_frames: u64,
    /// Frames advanced through the CabSim convolution (IR cells only).
    pub cabsim_frames: u64,
    /// Frames actually published to and consumed from the `DspBridge` by a
    /// fresh-generation read (the playback-side contract), not produced frames.
    pub bridge_frames: u64,
    /// Blocks whose bridge read returned no fresh generation (skipped or empty).
    pub bridge_undelivered: u64,
    /// Blocks whose delivered frame count differed from the DSP output count.
    pub bridge_mismatch: u64,
    /// Frames advanced through the recording transport (recording cells only).
    pub recording_frames: u64,
    pub recording_accepted: u64,
    pub recording_overruns: u64,
}

impl CellProgress {
    pub(super) fn samples(&self) -> u64 {
        self.frames.saturating_mul(2)
    }
}

/// Builds the mandatory stereo-decoupled CabSim pair (fail-closed).
fn build_cabsim_pair(ir_path: &Path, target_rate: u32, block_size: usize) -> Box<CabSimPair> {
    let ir =
        match CabSimLoadedIr::load_from_path(ir_path, target_rate, IrLevelPolicy::PeakNormalized) {
            Ok(ir) => ir,
            Err(e) => {
                eprintln!("pgo_workload: FATAL: IR load failed: {e}");
                process::exit(1);
            }
        };
    match CabSimPair::from_loaded_ir(&ir, block_size) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("pgo_workload: FATAL: CabSimPair init failed: {e}");
            process::exit(1);
        }
    }
}

/// Converts a dBFS threshold to the squared linear amplitude expected by
/// [`DspPipelineContext`], whose gate thresholds are compared against the
/// block mean-square energy.
fn gate_thresholds_sq(open_db: f32, close_db: f32) -> (f32, f32) {
    let open = 10.0_f32.powf(open_db / 20.0);
    let close = 10.0_f32.powf(close_db / 20.0);
    (open * open, close * close)
}

fn new_os_engine(factor: OversampleFactor, label: &str) -> OversampleEngine {
    match OversampleEngine::new(factor, MAX_RESAMP_BUF) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("pgo_workload: FATAL: OversampleEngine({label}) init failed: {e}");
            process::exit(1);
        }
    }
}

/// Runs one matrix cell: `cfg.blocks` blocks through the full DSP pipeline at
/// the cell's host rate / quantum / oversampling / CabSim / recording
/// configuration. Fail-closed: any construction failure aborts the process.
///
/// The neural models (the expensive construction) are built once per model by
/// the caller and reused across every cell of that model; only the per-cell
/// machinery (resampler, oversample engines, CabSim, buffers) is rebuilt.
pub(super) fn run_cell(
    model_l: &mut Option<Box<StaticModel>>,
    model_r: &mut Option<Box<StaticModel>>,
    model_sr: u32,
    stress_signal: &[f32],
    stereo_offset: usize,
    cfg: &CellConfig,
    ir_path: &Path,
) -> CellProgress {
    let quantum = cfg.quantum;
    let blocks = cfg.blocks;

    let mut resampler = match NamResampler::new(cfg.rate, model_sr) {
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "pgo_workload: FATAL: failed to create resampler {}→{}: {e}",
                cfg.rate, model_sr
            );
            process::exit(1);
        }
    };
    // Production streaming adapter, sized exactly like `CaptureState::init`
    // (`StreamingResampleBuffer::new(host_rate, model_rate, MAX_RESAMP_BUF)`).
    let mut stream_resample = match StreamingResampleBuffer::new(cfg.rate, model_sr, MAX_RESAMP_BUF)
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "pgo_workload: FATAL: streaming resampler {}→{model_sr} failed: {e}",
                cfg.rate
            );
            process::exit(1);
        }
    };

    let target_rate = model_sr.max(cfg.rate);
    let mut conv = if cfg.cabsim_ir {
        Some(build_cabsim_pair(ir_path, target_rate, quantum))
    } else {
        None
    };

    let gate_params = GateParams::default();
    let mut silence_hysteresis = DynamicHysteresis::new();
    let mut mono_hysteresis = DynamicHysteresis::new();
    let mut process_mono = false;
    let rt_status = RtStatusFlags::default();
    let mut adaptive = AdaptiveCompute::new(AdaptiveComputeMode::Off);

    let mut bridge = DspBridge::new_boxed();
    // SAFETY: `bridge` is exclusively owned by this thread and outlives the reader; the
    // reader accesses only the front-buffer while each writer call targets the back-buffer.
    let bridge_reader = unsafe { DspBridgeReader::new(&raw mut *bridge) };
    let mut last_bridge_gen: u64 = 0;

    let mut resamp_out_l = vec![0.0; MAX_RESAMP_BUF];
    let mut resamp_out_r = vec![0.0; MAX_RESAMP_BUF];

    let (threshold_open_sq, threshold_close_sq) = if cfg.gate {
        gate_thresholds_sq(
            gate_params.threshold_open_db,
            gate_params.threshold_close_db,
        )
    } else {
        (0.0f32, 0.0f32)
    };

    let mut signal_offset: usize = 0;

    let os_factor = match cfg.os_mode {
        MODE_OFF => OversampleFactor::Off,
        MODE_2X => OversampleFactor::X2,
        MODE_4X => OversampleFactor::X4,
        other => {
            eprintln!("pgo_workload: FATAL: unknown oversampling mode {other:?}");
            process::exit(1);
        }
    };
    let mut os_l = new_os_engine(os_factor, "L");
    let mut os_r = new_os_engine(os_factor, "R");

    let os_scratch_len = OversampleEngine::required_scratch_len(os_factor, MAX_RESAMP_BUF);
    let mut os_in_l = vec![0.0f32; os_scratch_len];
    let mut os_in_r = vec![0.0f32; os_scratch_len];
    let mut os_model_l = vec![0.0f32; os_scratch_len];
    let mut os_model_r = vec![0.0f32; os_scratch_len];
    let mut xfd_l = vec![0.0f32; MAX_RESAMP_BUF];
    let mut xfd_r = vec![0.0f32; MAX_RESAMP_BUF];
    let mut samples_l = vec![0.0f32; quantum];
    let mut samples_r = vec![0.0f32; quantum];

    let mut recording = cfg.recording.then(RecordingPipe::new);
    let mut progress = CellProgress {
        blocks,
        resampler_frames: blocks.saturating_mul(quantum as u64),
        ..CellProgress::default()
    };

    for _ in 0..blocks {
        for j in 0..quantum {
            let idx = (signal_offset + j) % stress_signal.len();
            samples_l[j] = stress_signal[idx];
            samples_r[j] = stress_signal[(idx + stereo_offset) % stress_signal.len()];
        }
        signal_offset = (signal_offset + quantum) % stress_signal.len();
        // SAFETY: `bridge` is exclusively owned by this benchmarking thread; `bridge_writer`
        // narrows writes strictly to the inactive back-buffer without concurrent reader conflicts.
        let bridge_writer = unsafe { Some(DspBridgeWriter::new(&raw mut *bridge)) };

        let ctx = DspPipelineContext {
            channel_mode: neural_amp_modeler_rs::loader::ChannelMode::DualMono,
            resampler: &mut resampler,
            os_l: &mut os_l,
            os_r: &mut os_r,
            active_model_l: model_l,
            active_model_r: model_r,
            input_gain_mult: 1.0,
            output_gain_mult: 1.0,
            gate_params: &gate_params,
            silence_hysteresis: &mut silence_hysteresis,
            mono_hysteresis: &mut mono_hysteresis,
            threshold_open_sq,
            threshold_close_sq,
            process_mono: &mut process_mono,
            rt_status: &rt_status,
            adaptive: &mut adaptive,
            bridge_writer,
            conv: None,
            conv_pair: conv.as_deref_mut(),
            sri_l: None,
            sri_r: None,
        };

        let bufs = StreamingDspBuffers {
            resamp_out_l: &mut resamp_out_l,
            resamp_out_r: &mut resamp_out_r,
            os_in_l: &mut os_in_l,
            os_in_r: &mut os_in_r,
            os_model_l: &mut os_model_l,
            os_model_r: &mut os_model_r,
            crossfade_scratch_l: &mut xfd_l,
            crossfade_scratch_r: &mut xfd_r,
        };

        let n_pw = capture_dsp_pipeline_streaming(
            &mut samples_l,
            &mut samples_r,
            quantum,
            ctx,
            &mut stream_resample,
            bufs,
            model_sr,
        );
        progress.frames += n_pw as u64;
        match bridge_reader.read_block(&mut last_bridge_gen, |src_l, _| src_l.len()) {
            Some(delivered) => {
                progress.bridge_frames += delivered as u64;
                if delivered != n_pw {
                    progress.bridge_mismatch += 1;
                }
            }
            None => progress.bridge_undelivered += 1,
        }
        if cfg.os_mode != MODE_OFF {
            progress.oversample_frames += n_pw as u64;
        }
        if cfg.cabsim_ir {
            progress.cabsim_frames += n_pw as u64;
        }
        if let Some(rec) = recording.as_mut() {
            rec.push(&resamp_out_l, &resamp_out_r, n_pw);
        }
    }

    if progress.bridge_undelivered > 0 || progress.bridge_mismatch > 0 {
        eprintln!(
            "pgo_workload: FATAL: DspBridge delivery failed for {} blocks ({} frame-count mismatches)",
            progress.bridge_undelivered, progress.bridge_mismatch
        );
        process::exit(1);
    }

    if let Some(mut rec) = recording {
        rec.finish();
        progress.recording_frames = rec.frames;
        progress.recording_accepted = rec.accepted;
        progress.recording_overruns = rec.overruns;
    }

    drop(conv);
    drop(resampler);
    drop(bridge);

    progress
}
