// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Closed-gate cabinet-tail post-processing continuity.
//!
//! `run_capture_dsp_pipeline` skips neural inference while EcoSilence is
//! closed but still drains the cabinet tail. The tail branch must stay on the
//! same post-cabinet chain as the open path: DC blocker, per-sample output and
//! calibration smoothers, then the output stage. These tests drive the real
//! pipeline and compare every delivered frame against an independent `f64`
//! recurrence:
//!
//! * the cabinet output is reconstructed from the exact gate-gated input and
//!   the linear kernel (UPOLS latency = one partition for the WAV-IR pair;
//!   the neural fixtures only use the tap-zero kernel and are memoryless);
//! * the DC blocker and both output smoothers are replayed in `f64` from their
//!   documented recurrences;
//! * delivered audio (open, fade and drained tail) must match the reference,
//!   while gate-closed `Silence` markers stay literal silence and must not
//!   advance the post-cabinet state.

use super::*;
use crate::recording::buffer::{CONTROL_CAPACITY, ControlPayload};
use crate::recording::pool::{POOL_CAPACITY, PoolConsumer, RecordingPool};
use crate::recording::transport::RecordingSender;
use crate::standalone::cabinet::{CabAssetKind, CabNamSlot, build_cab_nam_slot};
use crate::standalone::cli::GateConfig;
use crate::standalone::pw_host::capture::state::CaptureState;
use crate::standalone::pw_host::rt_callback::recording_tx::{
    send_recording_audio, send_recording_quantum,
};
use neural_amp_modeler_rs::SystemSnapshot;
use neural_amp_modeler_rs::common::spsc::{RT_STATUS_IS_SILENT, RtStatusFlags};
use neural_amp_modeler_rs::dsp::cabsim::adapter::{CabSimAdapter, CabSimPair};
use neural_amp_modeler_rs::dsp::cabsim::conv::ConvEngine;
use neural_amp_modeler_rs::dsp::oversample::OversampleFactor;
use neural_amp_modeler_rs::dsp::pipeline::{DspPipelineContext, StreamingDspBuffers};

const N: usize = 64;
const HOST_RATE: u32 = 48_000;
const PARTITION: usize = 64;

/// Absolute tolerance between the f32 production path (UPOLS FFT convolution
/// plus f32 SIMD gain) and the f64 direct-convolution recurrence.
///
/// The open path measures below `3e-6`; the pre-fix tail diverges by more than
/// `1e-2`, so this bound separates rounding noise from the defect without
/// relaxing the comparison.
const TOL: f64 = 6.0e-5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockKind {
    Normal,
    Tail,
    Marker,
}

#[derive(Clone, Copy)]
enum Event {
    Output(f32),
    Cal(f32),
}

// ── Independent f64 reference ────────────────────────────────────────────────

#[derive(Clone, Copy, Debug)]
struct RefSmoother {
    current: f64,
    target: f64,
    alpha: f64,
}

impl RefSmoother {
    fn new(value: f32) -> Self {
        let value = f64::from(value);
        let alpha = 1.0 - (-(2.0 * std::f64::consts::PI * 20.0) / f64::from(HOST_RATE)).exp();
        Self {
            current: value,
            target: value,
            alpha: alpha.clamp(0.0, 1.0),
        }
    }

    fn set_target(&mut self, value: f32) {
        if value.is_finite() {
            self.target = f64::from(value);
        }
    }

    fn settled_at(&self, value: f64) -> bool {
        (value - self.target).abs() <= 1e-6 * self.target.abs().max(1.0)
    }

    fn tick(&mut self) -> f32 {
        if !self.target.is_finite() {
            self.target = 0.0;
        }
        if !self.current.is_finite() {
            self.current = self.target;
            return self.current as f32;
        }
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
}

struct RefPost {
    dc_enabled: bool,
    z1_l: f64,
    z1_r: f64,
    b0: f64,
    b1: f64,
    a1: f64,
    output_gain: RefSmoother,
    cal_out: RefSmoother,
}

impl RefPost {
    fn new(dc_enabled: bool) -> Self {
        let r = (-2.0 * std::f64::consts::PI * 5.0 / f64::from(HOST_RATE)).exp();
        let b0 = (1.0 + r) * 0.5;
        Self {
            dc_enabled,
            z1_l: 0.0,
            z1_r: 0.0,
            b0,
            b1: -b0,
            a1: -r,
            output_gain: RefSmoother::new(1.0),
            cal_out: RefSmoother::new(1.0),
        }
    }

    fn set_output_target(&mut self, value: f32) {
        self.output_gain.set_target(value);
    }

    fn set_cal_target(&mut self, value: f32) {
        self.cal_out.set_target(value);
    }

    fn dc_mono(&mut self, x: f32) -> f32 {
        let x = f64::from(x);
        let y = self.b0.mul_add(x, self.z1_l);
        self.z1_l = self.b1.mul_add(x, -self.a1 * y);
        y as f32
    }

    fn dc_right(&mut self, x: f32) -> f32 {
        let x = f64::from(x);
        let y = self.b0.mul_add(x, self.z1_r);
        self.z1_r = self.b1.mul_add(x, -self.a1 * y);
        y as f32
    }

    fn process(&mut self, x_l: &[f32], x_r: &[f32], out_mono: bool) -> (Vec<f32>, Vec<f32>) {
        let n = x_l.len();
        let mut left = vec![0.0f32; n];
        let mut right = vec![0.0f32; n];
        if self.dc_enabled {
            for (dst, &src) in left.iter_mut().zip(x_l) {
                *dst = self.dc_mono(src);
            }
            if out_mono {
                right.copy_from_slice(&left);
            } else {
                for (dst, &src) in right.iter_mut().zip(x_r) {
                    *dst = self.dc_right(src);
                }
            }
        } else {
            left.copy_from_slice(x_l);
            if out_mono {
                right.copy_from_slice(&left);
            } else {
                right.copy_from_slice(x_r);
            }
        }
        for i in 0..n {
            let gain = self.output_gain.tick() * self.cal_out.tick();
            left[i] *= gain;
            if !out_mono {
                right[i] *= gain;
            }
        }
        if out_mono {
            right.copy_from_slice(&left);
        }
        (left, right)
    }
}

fn sparse_conv(history: &[f32], taps: &[(usize, f32)], latency: usize, out_len: usize) -> Vec<f32> {
    let start = history.len() - out_len;
    let mut out = vec![0.0f32; out_len];
    for (i, sample) in out.iter_mut().enumerate() {
        let t = start + i;
        let Some(base) = t.checked_sub(latency) else {
            continue;
        };
        let mut acc = 0.0f64;
        for &(delay, value) in taps {
            if base >= delay {
                acc += f64::from(value) * f64::from(history[base - delay]);
            }
        }
        *sample = acc as f32;
    }
    out
}

/// Cabinet reference for the fixtures used here. The neural kernels only carry
/// a tap-zero weight; the receptive-field padding exists solely to size the
/// drain budget (200-sample tails), not to add memory.
enum RefCab {
    Wav {
        taps_l: Vec<(usize, f32)>,
        taps_r: Vec<(usize, f32)>,
        history_l: Vec<f32>,
        history_r: Vec<f32>,
    },
    Nam {
        weights: Vec<f32>,
        history_l: Vec<f32>,
        history_r: Vec<f32>,
    },
}

impl RefCab {
    fn wav(taps_l: Vec<(usize, f32)>, taps_r: Vec<(usize, f32)>) -> Self {
        Self::Wav {
            taps_l,
            taps_r,
            history_l: Vec::new(),
            history_r: Vec::new(),
        }
    }

    fn nam_stereo(weights: Vec<f32>) -> Self {
        Self::Nam {
            weights,
            history_l: Vec::new(),
            history_r: Vec::new(),
        }
    }

    fn next(
        &mut self,
        u_l: &[f32],
        u_r: &[f32],
        process_mono: bool,
        kind: BlockKind,
    ) -> (Vec<f32>, Vec<f32>) {
        let n = u_l.len();
        if kind == BlockKind::Marker {
            return (vec![0.0; n], vec![0.0; n]);
        }
        match self {
            Self::Wav {
                taps_l,
                taps_r,
                history_l,
                history_r,
            } => {
                history_l.extend_from_slice(u_l);
                history_r.extend_from_slice(u_r);
                let left = sparse_conv(history_l, taps_l, PARTITION, n);
                // Mono path mirrors the L signal into both cabinet lanes even
                // though R carries its own taps, so the R lane's convolution
                // history is the L history. Stereo paths use the R history.
                let right_history = if process_mono { history_l } else { history_r };
                let right = sparse_conv(right_history, taps_r, PARTITION, n);
                (left, right)
            }
            Self::Nam {
                weights,
                history_l,
                history_r,
            } => {
                history_l.extend_from_slice(u_l);
                history_r.extend_from_slice(u_r);
                let mut left = vec![0.0f32; n];
                let mut right = vec![0.0f32; n];
                if weights.len() == 1 {
                    let w = weights[0];
                    for i in 0..n {
                        let idx = history_l.len() - n + i;
                        left[i] = w * history_l[idx];
                        right[i] = if process_mono {
                            left[i]
                        } else {
                            w * history_r[idx]
                        };
                    }
                } else {
                    for i in 0..n {
                        let idx = history_l.len() - n + i;
                        let mix = if process_mono {
                            history_l[idx]
                        } else {
                            0.5 * (history_l[idx] + history_r[idx])
                        };
                        left[i] = weights[0] * mix;
                        right[i] = weights[1] * mix;
                    }
                }
                (left, right)
            }
        }
    }
}

// ── Real pipeline harness ────────────────────────────────────────────────────

struct Harness {
    state: CaptureState,
    rt_status: RtStatusFlags,
    wav_pair: Option<Box<CabSimPair>>,
    nam_slot: Option<Box<CabNamSlot>>,
    target_bypass: bool,
    nam_stereo_out: bool,
}

struct BlockInfo {
    n_pw: usize,
    silence_frames: usize,
    tail_draining: bool,
    process_mono: bool,
    is_silent: bool,
    remaining_tail: usize,
    out_l: Vec<f32>,
    out_r: Vec<f32>,
    gains: Vec<f32>,
}

impl Harness {
    fn new(
        state: CaptureState,
        wav_pair: Option<Box<CabSimPair>>,
        nam_slot: Option<Box<CabNamSlot>>,
    ) -> Self {
        let nam_stereo_out = nam_slot.as_deref().is_some_and(CabNamSlot::is_stereo_out);
        Self {
            state,
            rt_status: RtStatusFlags::new(),
            wav_pair,
            nam_slot,
            target_bypass: false,
            nam_stereo_out,
        }
    }

    fn run(&mut self, samples_l: &mut [f32], samples_r: &mut [f32], n: usize) -> BlockInfo {
        let ctx = DspPipelineContext {
            channel_mode: neural_amp_modeler_rs::loader::ChannelMode::DualMono,
            resampler: &mut self.state.resampler,
            os_l: &mut self.state.os_l,
            os_r: &mut self.state.os_r,
            active_model_l: &mut self.state.active_model_l,
            active_model_r: &mut self.state.active_model_r,
            input_gain_mult: self.state.input_gain_mult,
            output_gain_mult: self.state.output_gain_mult,
            gate_params: &self.state.gate_params,
            silence_hysteresis: &mut self.state.silence_hysteresis,
            mono_hysteresis: &mut self.state.mono_hysteresis,
            threshold_open_sq: 0.0,
            threshold_close_sq: 0.0,
            process_mono: &mut self.state.process_mono,
            rt_status: &self.rt_status,
            adaptive: &mut self.state.adaptive_compute,
            bridge_writer: None,
            conv: None,
            conv_pair: self.wav_pair.as_deref_mut(),
            sri_l: None,
            sri_r: None,
        };
        let bufs = StreamingDspBuffers {
            resamp_out_l: &mut *self.state.resamp_out_l,
            resamp_out_r: &mut *self.state.resamp_out_r,
            os_in_l: &mut self.state.os_in_l,
            os_in_r: &mut self.state.os_in_r,
            os_model_l: &mut self.state.os_model_l,
            os_model_r: &mut self.state.os_model_r,
            crossfade_scratch_l: &mut *self.state.xfd_scratch_l,
            crossfade_scratch_r: &mut *self.state.xfd_scratch_r,
        };
        let cab = PipeCabRuntime {
            nam_slot: self.nam_slot.as_deref_mut(),
            target_bypass: self.target_bypass,
            dry_delay: &mut self.state.cab_dry_delay,
            bypass_state: &mut self.state.cab_bypass_state,
            tail_hysteresis: &mut self.state.tail_hysteresis,
            tail_draining: &mut self.state.tail_draining,
        };
        let outcome = run_capture_dsp_pipeline(
            samples_l,
            samples_r,
            n,
            ctx,
            &mut self.state.stream,
            bufs,
            HOST_RATE,
            self.state.user_input_gain_mult,
            &mut self.state.smoother_input_gain,
            &mut self.state.smoother_output_gain,
            &mut self.state.smoother_cal_in,
            &mut self.state.smoother_cal_out,
            &mut self.state.gate,
            &mut self.state.dc_blocker,
            cab,
            crate::standalone::rt_setup::rdtsc_nanos(),
            0,
        );

        let is_silent = self.rt_status.check_flag(RT_STATUS_IS_SILENT);
        let remaining_tail = self
            .wav_pair
            .as_deref()
            .map_or(0, |pair| pair.remaining_tail_samples())
            .max(
                self.nam_slot
                    .as_deref()
                    .map_or(0, CabNamSlot::remaining_tail_samples),
            );

        let mut gains = vec![1.0f32; n];
        let mut gains_r = vec![1.0f32; n];
        self.state
            .gate
            .apply_gain(&mut gains, &mut gains_r, n, false);

        BlockInfo {
            n_pw: outcome.n_pw,
            silence_frames: outcome.silence_frames,
            tail_draining: self.state.tail_draining,
            process_mono: self.state.process_mono,
            is_silent,
            remaining_tail,
            out_l: self.state.resamp_out_l[..n].to_vec(),
            out_r: self.state.resamp_out_r[..n].to_vec(),
            gains,
        }
    }
}

fn apply_event(harness: &mut Harness, reference: &mut RefPost, event: Event) {
    match event {
        Event::Output(value) => {
            harness.state.user_output_gain_mult = value;
            harness.state.output_gain_mult = value * harness.state.model_output_mult_adj;
            harness.state.smoother_output_gain.set_target(value);
            reference.set_output_target(value);
        }
        Event::Cal(value) => {
            harness.state.model_output_mult_adj = value;
            harness.state.output_gain_mult = harness.state.user_output_gain_mult * value;
            harness.state.smoother_cal_out.set_target(value);
            reference.set_cal_target(value);
        }
    }
}

struct Record {
    block: usize,
    kind: BlockKind,
    n_pw: usize,
    silence_frames: usize,
    tail_draining: bool,
    process_mono: bool,
    remaining_tail: usize,
    error: f64,
}

struct SessionOutcome {
    records: Vec<Record>,
    max_error_normal: f64,
    max_error_tail: f64,
    max_error_reopen_first: f64,
    tail_blocks: usize,
    marker_blocks: usize,
}

fn max_abs_diff(left: &[f32], right: &[f32]) -> f64 {
    left.iter()
        .zip(right)
        .map(|(&a, &b)| (f64::from(a) - f64::from(b)).abs())
        .fold(0.0f64, f64::max)
}

#[expect(
    clippy::too_many_arguments,
    reason = "session driver keeps the scenario explicit: pipeline, both references, schedule and phase boundaries"
)]
fn run_session(
    harness: &mut Harness,
    ref_cab: &mut RefCab,
    ref_post: &mut RefPost,
    total_blocks: usize,
    warmup_blocks: usize,
    reopen_block: usize,
    mut input_at: impl FnMut(usize) -> (f32, f32),
    scheduled: &[(usize, Event)],
    after_first_tail: &[Event],
) -> SessionOutcome {
    let wav_ir_stereo = matches!(
        ref_cab,
        RefCab::Wav {
            taps_l,
            taps_r,
            ..
        } if taps_l != taps_r
    );
    let mut records = Vec::with_capacity(total_blocks);
    let mut max_error_normal = 0.0f64;
    let mut max_error_tail = 0.0f64;
    let mut max_error_reopen_first = 0.0f64;
    let mut tail_blocks = 0usize;
    let mut marker_blocks = 0usize;
    let mut first_tail_seen = false;
    let mut reopen_sampled = false;

    for block in 0..total_blocks {
        for &(at, event) in scheduled {
            if at == block {
                apply_event(harness, ref_post, event);
            }
        }

        let (l, r) = input_at(block);
        let mut samples_l = vec![l; N];
        let mut samples_r = vec![r; N];
        let input_l = samples_l.clone();
        let input_r = samples_r.clone();
        let info = harness.run(&mut samples_l, &mut samples_r, N);

        let kind = if info.n_pw == 0 {
            BlockKind::Marker
        } else if info.is_silent {
            BlockKind::Tail
        } else {
            BlockKind::Normal
        };

        let (u_l, u_r) = if kind == BlockKind::Marker {
            (vec![0.0f32; N], vec![0.0f32; N])
        } else {
            (
                input_l
                    .iter()
                    .zip(&info.gains)
                    .map(|(&x, &g)| x * g)
                    .collect::<Vec<f32>>(),
                input_r
                    .iter()
                    .zip(&info.gains)
                    .map(|(&x, &g)| x * g)
                    .collect::<Vec<f32>>(),
            )
        };
        let (cab_l, cab_r) = ref_cab.next(&u_l, &u_r, info.process_mono, kind);

        let error = if kind == BlockKind::Marker {
            0.0
        } else {
            let out_mono = info.process_mono && !harness.nam_stereo_out && !wav_ir_stereo;
            let (ref_l, ref_r) = ref_post.process(&cab_l, &cab_r, out_mono);
            max_abs_diff(&info.out_l, &ref_l).max(max_abs_diff(&info.out_r, &ref_r))
        };

        match kind {
            BlockKind::Normal => {
                if block < warmup_blocks || block >= reopen_block {
                    max_error_normal = max_error_normal.max(error);
                }
                if block == reopen_block && !reopen_sampled {
                    max_error_reopen_first = error;
                    reopen_sampled = true;
                }
            }
            BlockKind::Tail => {
                tail_blocks += 1;
                max_error_tail = max_error_tail.max(error);
                if !first_tail_seen {
                    first_tail_seen = true;
                    for &event in after_first_tail {
                        apply_event(harness, ref_post, event);
                    }
                }
            }
            BlockKind::Marker => marker_blocks += 1,
        }

        records.push(Record {
            block,
            kind,
            n_pw: info.n_pw,
            silence_frames: info.silence_frames,
            tail_draining: info.tail_draining,
            process_mono: info.process_mono,
            remaining_tail: info.remaining_tail,
            error,
        });
    }

    SessionOutcome {
        records,
        max_error_normal,
        max_error_tail,
        max_error_reopen_first,
        tail_blocks,
        marker_blocks,
    }
}

fn capture_state(
    open_db: f32,
    close_db: f32,
    mono_epsilon: Option<f32>,
    dc_enabled: bool,
) -> CaptureState {
    let sys = SystemSnapshot::capture();
    let mut state = CaptureState::init(
        &sys,
        OversampleFactor::Off,
        GateConfig::Threshold {
            threshold_open_db: open_db,
            threshold_close_db: close_db,
        },
    );
    if let Some(eps) = mono_epsilon {
        state.gate_params.mono_epsilon = eps;
    }
    if !dc_enabled {
        state.dc_blocker.set_enabled(false);
    }
    state
}

fn taps_to_ir(taps: &[(usize, f32)], len: usize) -> Vec<f32> {
    let mut ir = vec![0.0f32; len];
    for &(delay, value) in taps {
        ir[delay] = value;
    }
    ir
}

fn make_wav_pair(
    taps_l: &[(usize, f32)],
    taps_r: &[(usize, f32)],
    ir_len: usize,
) -> Box<CabSimPair> {
    let engine_l = ConvEngine::new(&taps_to_ir(taps_l, ir_len), PARTITION).expect("conv L");
    let engine_r = ConvEngine::new(&taps_to_ir(taps_r, ir_len), PARTITION).expect("conv R");
    Box::new(CabSimPair::new(
        Box::new(CabSimAdapter::new(Box::new(engine_l)).expect("adapter L")),
        Box::new(CabSimAdapter::new(Box::new(engine_r)).expect("adapter R")),
        HOST_RATE,
        taps_l == taps_r,
    ))
}

fn build_nam_slot(json: &str) -> Box<CabNamSlot> {
    let sys = SystemSnapshot::capture();
    Box::new(
        build_cab_nam_slot(
            json.as_bytes(),
            CabAssetKind::NamModel,
            "cab.nam",
            HOST_RATE,
            &sys,
        )
        .expect("neural cabinet builds"),
    )
}

fn assert_markers(records: &[Record]) {
    for record in records.iter().filter(|r| r.kind == BlockKind::Marker) {
        assert_eq!(
            record.n_pw, 0,
            "block {}: marker must not deliver audio",
            record.block
        );
        assert_eq!(
            record.silence_frames, N,
            "block {}: marker must carry the processed frame count",
            record.block
        );
        assert!(
            !record.tail_draining,
            "block {}: an exhausted tail must be unmarked",
            record.block
        );
    }
}

fn assert_tails(records: &[Record]) {
    for record in records.iter().filter(|r| r.kind == BlockKind::Tail) {
        assert_eq!(
            record.n_pw, N,
            "block {}: a draining tail is audio, not a marker",
            record.block
        );
        assert_eq!(
            record.silence_frames, 0,
            "block {}: a draining tail must not report silence",
            record.block
        );
        assert!(
            record.tail_draining,
            "block {}: a draining quantum must be marked as an active tail",
            record.block
        );
        assert!(
            record.error <= TOL,
            "block {}: drained frame diverges by {:.3e}",
            record.block,
            record.error
        );
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

/// Output/calibration moves during fade + drain, DC enabled,
/// asymmetric L/R WAV-IR tails. The tail must stay on the same post-cabinet
/// chain as the open path.
#[test]
fn eco_tail_drain_matches_f64_post_stage_reference() {
    let taps_l = vec![(0usize, 0.5f32), (3000, 0.5)];
    let taps_r = vec![(0usize, 0.35f32), (3100, 0.45)];
    // Stereo isolation: pin the mono detector off so the asymmetric pair is
    // processed as an independent stereo pair for the whole session.
    let state = capture_state(-40.0, -50.0, Some(0.0), true);
    let mut harness = Harness::new(state, Some(make_wav_pair(&taps_l, &taps_r, 3200)), None);
    let mut ref_cab = RefCab::wav(taps_l, taps_r);
    let mut ref_post = RefPost::new(true);

    let outcome = run_session(
        &mut harness,
        &mut ref_cab,
        &mut ref_post,
        230,
        60,
        190,
        |block| {
            if block < 60 {
                (0.30, -0.20)
            } else if block < 190 {
                (0.0, 0.0)
            } else {
                (0.25, -0.15)
            }
        },
        &[(100, Event::Output(0.5)), (180, Event::Output(1.0))],
        &[Event::Cal(0.8)],
    );

    assert!(
        outcome.tail_blocks >= 40,
        "expected a long WAV tail, got {} drained blocks",
        outcome.tail_blocks
    );
    assert!(
        outcome.marker_blocks >= 20,
        "expected gate-closed markers after the drain, got {}",
        outcome.marker_blocks
    );
    assert_tails(&outcome.records);
    assert_markers(&outcome.records);
    assert!(
        outcome.max_error_tail <= TOL,
        "tail diverges from the f64 post-cabinet reference: max error {:.3e} > {:.1e}",
        outcome.max_error_tail,
        TOL
    );
    assert!(
        outcome.max_error_normal <= TOL,
        "open/reopened audio diverges from the reference: max error {:.3e} > {:.1e}",
        outcome.max_error_normal,
        TOL
    );
    assert!(
        outcome.max_error_reopen_first <= TOL,
        "first block after reopening diverges: max error {:.3e}",
        outcome.max_error_reopen_first
    );
}

/// Control: with the DC blocker disabled and no gain move, the tail is a
/// plain linear-convolution ring-out. This validates the convolution/time
/// alignment of the reference and isolates the defect to DC + smoothing.
#[test]
fn eco_tail_drain_dc_off_stable_gain_matches_reference() {
    let taps_l = vec![(0usize, 0.5f32), (3000, 0.5)];
    let taps_r = vec![(0usize, 0.35f32), (3100, 0.45)];
    let state = capture_state(-40.0, -50.0, Some(0.0), false);
    let mut harness = Harness::new(state, Some(make_wav_pair(&taps_l, &taps_r, 3200)), None);
    let mut ref_cab = RefCab::wav(taps_l, taps_r);
    let mut ref_post = RefPost::new(false);

    let outcome = run_session(
        &mut harness,
        &mut ref_cab,
        &mut ref_post,
        230,
        60,
        190,
        |block| {
            if block < 60 {
                (0.30, -0.20)
            } else if block < 190 {
                (0.0, 0.0)
            } else {
                (0.25, -0.15)
            }
        },
        &[],
        &[],
    );

    assert!(outcome.tail_blocks >= 40);
    assert_tails(&outcome.records);
    assert_markers(&outcome.records);
    assert!(
        outcome.max_error_tail <= TOL,
        "DC-off stable-gain tail must match direct convolution: max error {:.3e}",
        outcome.max_error_tail
    );
    assert!(outcome.max_error_normal <= TOL);
}

/// Mono input (mono detector active) with a neural 1x1 cabinet. The tail
/// drains mono and must keep DC/smoothing continuity.
#[test]
fn eco_tail_mono_neural_cabinet_matches_reference() {
    let mut weights = vec![0.0f32; 200];
    weights[0] = 1.0;
    let json = format!(
        r#"{{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{{"receptive_field":200,"bias":false}},"weights":{weights:?}}}"#
    );
    let slot = build_nam_slot(&json);
    assert_eq!(slot.tail_budget, 200);

    let state = capture_state(-40.0, -50.0, None, true);
    let mut harness = Harness::new(state, None, Some(slot));
    let mut ref_cab = RefCab::nam_stereo(vec![1.0]);
    let mut ref_post = RefPost::new(true);

    let outcome = run_session(
        &mut harness,
        &mut ref_cab,
        &mut ref_post,
        230,
        60,
        190,
        |block| {
            if block < 60 {
                (0.4, 0.4)
            } else if block < 190 {
                (0.0, 0.0)
            } else {
                (0.3, 0.3)
            }
        },
        &[(38, Event::Output(0.5)), (180, Event::Output(1.0))],
        &[Event::Cal(0.8)],
    );

    assert_eq!(
        outcome.tail_blocks, 4,
        "a 200-sample budget drains in four 64-frame quanta"
    );
    assert!(
        outcome
            .records
            .iter()
            .filter(|r| r.kind == BlockKind::Tail)
            .all(|r| r.process_mono),
        "a mono-detected tail must drain through the mono path"
    );
    assert_tails(&outcome.records);
    assert_markers(&outcome.records);
    assert!(
        outcome.max_error_tail <= TOL,
        "mono neural tail diverges: max error {:.3e}",
        outcome.max_error_tail
    );
    assert!(outcome.max_error_normal <= TOL);
    assert!(outcome.max_error_reopen_first <= TOL);
}

/// Neural 1x2 cabinet: the final drain quantum advances only 8 cabinet
/// samples but must still run the full post-cabinet chain over all 64 frames
/// (the rest are zeros that expose the DC free response).
#[test]
fn eco_tail_neural_1to2_partial_final_block_matches_reference() {
    let mut weights = vec![0.0f32; 400];
    weights[0] = 0.6;
    weights[200] = -0.3;
    let json = format!(
        r#"{{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{{"receptive_field":200,"bias":false,"in_channels":1,"out_channels":2}},"weights":{weights:?}}}"#
    );
    let slot = build_nam_slot(&json);
    assert_eq!(slot.tail_budget, 200);

    let state = capture_state(-40.0, -50.0, None, true);
    let mut harness = Harness::new(state, None, Some(slot));
    let mut ref_cab = RefCab::nam_stereo(vec![0.6, -0.3]);
    let mut ref_post = RefPost::new(true);

    let outcome = run_session(
        &mut harness,
        &mut ref_cab,
        &mut ref_post,
        230,
        60,
        190,
        |block| {
            if block < 60 {
                (0.4, 0.4)
            } else if block < 190 {
                (0.0, 0.0)
            } else {
                (0.3, 0.3)
            }
        },
        &[(38, Event::Output(0.5)), (180, Event::Output(1.0))],
        &[Event::Cal(0.8)],
    );

    assert_eq!(
        outcome.tail_blocks, 4,
        "a 200-sample budget drains in 4 quanta"
    );
    assert!(
        outcome
            .records
            .iter()
            .any(|r| r.kind == BlockKind::Tail && r.remaining_tail == 0),
        "the last drained quantum must be a partial block (8 of 64 samples)"
    );
    assert_tails(&outcome.records);
    assert_markers(&outcome.records);
    assert!(
        outcome.max_error_tail <= TOL,
        "1->2 partial final tail block diverges: max error {:.3e}",
        outcome.max_error_tail
    );
    assert!(outcome.max_error_normal <= TOL);
    assert!(outcome.max_error_reopen_first <= TOL);
}

/// No cabinet: the closed gate must emit literal-silence markers instead of a
/// tail, and the post-cabinet state is not advanced.
#[test]
fn eco_closed_gate_without_cabinet_emits_markers() {
    let state = capture_state(-40.0, -50.0, Some(0.0), true);
    let mut harness = Harness::new(state, None, None);

    let mut markers = 0usize;
    let mut tail_seen = false;
    for block in 0..160 {
        let (l, r) = if block < 60 { (0.5, -0.4) } else { (0.0, 0.0) };
        let mut samples_l = vec![l; N];
        let mut samples_r = vec![r; N];
        let info = harness.run(&mut samples_l, &mut samples_r, N);
        if info.n_pw == 0 {
            assert_eq!(info.silence_frames, N);
            assert!(!info.tail_draining);
            markers += 1;
        } else if info.is_silent {
            tail_seen = true;
        }
    }
    assert!(
        markers > 0,
        "closed gate without a cabinet must emit markers"
    );
    assert!(!tail_seen, "no cabinet means no cabinet tail to drain");
}

/// Steady cabinet bypass: the dry path must not synthesize a tail; closure is
/// a literal marker.
#[test]
fn eco_steady_bypass_emits_markers_without_tail() {
    let taps_l = vec![(0usize, 0.5f32), (3000, 0.5)];
    let taps_r = vec![(0usize, 0.35f32), (3100, 0.45)];
    let state = capture_state(-40.0, -50.0, Some(0.0), true);
    let mut harness = Harness::new(state, Some(make_wav_pair(&taps_l, &taps_r, 3200)), None);
    harness.target_bypass = true;

    let mut markers = 0usize;
    for block in 0..160 {
        let (l, r) = if block < 60 { (0.5, -0.4) } else { (0.0, 0.0) };
        let mut samples_l = vec![l; N];
        let mut samples_r = vec![r; N];
        let info = harness.run(&mut samples_l, &mut samples_r, N);
        if info.n_pw == 0 {
            assert_eq!(info.silence_frames, N);
            assert!(!info.tail_draining);
            markers += 1;
        } else {
            assert!(!info.tail_draining, "steady bypass must not drain a tail");
        }
    }
    assert!(markers > 0, "steady bypass must reach literal markers");
}

/// Transition into bypass before closure: by closure the cabinet is steadily
/// bypassed, so no tail may drain.
#[test]
fn eco_bypass_transition_before_closure_skips_tail() {
    let taps_l = vec![(0usize, 0.5f32), (3000, 0.5)];
    let taps_r = vec![(0usize, 0.35f32), (3100, 0.45)];
    let state = capture_state(-40.0, -50.0, Some(0.0), true);
    let mut harness = Harness::new(state, Some(make_wav_pair(&taps_l, &taps_r, 3200)), None);

    let mut markers = 0usize;
    for block in 0..160 {
        if block == 55 {
            harness.target_bypass = true;
        }
        let (l, r) = if block < 60 { (0.5, -0.4) } else { (0.0, 0.0) };
        let mut samples_l = vec![l; N];
        let mut samples_r = vec![r; N];
        let info = harness.run(&mut samples_l, &mut samples_r, N);
        if info.n_pw == 0 {
            assert_eq!(info.silence_frames, N);
            assert!(!info.tail_draining);
            markers += 1;
        }
    }
    assert!(
        markers > 0,
        "a cabinet that is steadily bypassed at closure must emit markers"
    );
}

fn recording_sender_and_consumers() -> (
    RecordingSender,
    rtrb::Consumer<ControlPayload>,
    PoolConsumer<POOL_CAPACITY>,
) {
    let (control_p, control_c) =
        crate::recording::buffer::create_control_ring_buffer(CONTROL_CAPACITY);
    let pool = RecordingPool::<POOL_CAPACITY>::new();
    let (pool_p, pool_c) = pool.split();
    (
        RecordingSender::from_parts(Some(control_p), Some(pool_p)),
        control_c,
        pool_c,
    )
}

/// Recording contract: a draining quantum is persisted as audio with its real
/// samples; an exhausted tail is a zero-frame silence marker carrying the
/// processed frame count. The audio path must be preceded by a pending marker.
#[test]
fn eco_tail_records_audio_and_exhaustion_records_marker() {
    let mut weights = vec![0.0f32; 200];
    weights[0] = 1.0;
    let json = format!(
        r#"{{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{{"receptive_field":200,"bias":false}},"weights":{weights:?}}}"#
    );
    let slot = build_nam_slot(&json);
    let state = capture_state(-40.0, -50.0, None, true);
    let mut harness = Harness::new(state, None, Some(slot));
    let (mut sender, _control_c, mut pool_c) = recording_sender_and_consumers();

    let mut tail_pushed = false;
    let mut marker_seen = false;
    for block in 0..200 {
        let (l, r) = if block < 60 { (0.4, 0.4) } else { (0.0, 0.0) };
        let mut samples_l = vec![l; N];
        let mut samples_r = vec![r; N];
        let info = harness.run(&mut samples_l, &mut samples_r, N);

        if info.n_pw == N && info.is_silent && !tail_pushed {
            send_recording_quantum(
                &mut sender,
                true,
                HOST_RATE,
                info.n_pw,
                info.silence_frames,
                &info.out_l,
                &info.out_r,
                None,
            );
            let item = pool_c.try_pop().expect("tail audio descriptor");
            assert!(!item.is_control(), "tail must be recorded as audio");
            assert!(!item.is_silence(), "tail must not become a silence marker");
            let audio = item.block();
            assert_eq!(audio.frames(), N);
            let planar = audio.as_slice();
            assert_eq!(&planar[..N], info.out_l.as_slice());
            assert_eq!(&planar[N..2 * N], info.out_r.as_slice());
            assert!(item.release());
            tail_pushed = true;
        } else if info.n_pw == 0 {
            send_recording_quantum(
                &mut sender,
                true,
                HOST_RATE,
                0,
                info.silence_frames,
                &[],
                &[],
                None,
            );
            let audio_l = [0.1f32; 4];
            let audio_r = [0.2f32; 4];
            send_recording_audio(&mut sender, 4, &audio_l, &audio_r, None);
            let marker = pool_c.try_pop().expect("silence marker");
            assert!(marker.is_silence());
            assert_eq!(marker.silence_frames(), N as u16);
            assert!(marker.release());
            let audio = pool_c.try_pop().expect("audio after the marker");
            assert!(!audio.is_control());
            assert_eq!(audio.block().frames(), 4);
            assert!(audio.release());
            marker_seen = true;
            break;
        }
    }
    assert!(tail_pushed, "the session never drained a tail");
    assert!(marker_seen, "the session never reached an exhausted tail");
}
