// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Capture DSP pipeline orchestration.

use neural_amp_modeler_rs::common::spsc::{
    RT_STATUS_HOST_CONTRACT_VIOLATION, RT_STATUS_IS_SILENT, RtStatusFlags,
};
use neural_amp_modeler_rs::dsp::adaptive::AdaptiveCompute;
use neural_amp_modeler_rs::dsp::dc_blocker::DcBlocker;
use neural_amp_modeler_rs::dsp::gate::DynamicHysteresis;
use neural_amp_modeler_rs::dsp::noise_gate::NoiseGateMode;
use neural_amp_modeler_rs::dsp::pipeline::{
    DspBridgeWriter, DspPipelineContext, StreamingDspBuffers,
};
use neural_amp_modeler_rs::dsp::resampling::StreamingResampleBuffer;
use neural_amp_modeler_rs::dsp::smoother::ParamSmoother;

use super::process::PipeCabRuntime;

/// Outcome of one DSP pipeline run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct PipelineResult {
    /// Post-resampler output frames delivered to the bridge/recording.
    pub n_pw: usize,
    /// Frames intentionally suppressed by the `Silence` gate with no cabinet
    /// tail to drain. The recording path turns this into a zero-frame marker so
    /// the capture duration stays continuous; transport loss never sets it.
    pub silence_frames: usize,
}

/// Applies the output and calibration gains (their per-sample product) to the
/// post-cabinet block.
///
/// Settled smoothers take a block-constant fast path: the gain is the product of
/// the two targets (bit-identical to the per-sample `tick()` product, which snaps
/// to target once settled), skipped entirely at unity and multiplied directly
/// otherwise. Only a ramping block walks the smoothers per sample. Mono output
/// never touches the right channel.
#[inline]
fn apply_output_gain_smoothers(
    out_l: &mut [f32],
    out_r: &mut [f32],
    n: usize,
    out_mono: bool,
    smoother_output_gain: &mut ParamSmoother,
    smoother_cal_out: &mut ParamSmoother,
) {
    if smoother_output_gain.is_settled() && smoother_cal_out.is_settled() {
        let gain = smoother_output_gain.target_value() * smoother_cal_out.target_value();
        smoother_output_gain.snap_to_target();
        smoother_cal_out.snap_to_target();
        if gain != 1.0 {
            for l in out_l[..n].iter_mut() {
                *l *= gain;
            }
            if !out_mono {
                for r in out_r[..n].iter_mut() {
                    *r *= gain;
                }
            }
        }
        return;
    }

    if out_mono {
        for l in out_l[..n].iter_mut() {
            *l *= smoother_output_gain.tick() * smoother_cal_out.tick();
        }
    } else {
        for (l, r) in out_l[..n].iter_mut().zip(out_r[..n].iter_mut()) {
            let gain = smoother_output_gain.tick() * smoother_cal_out.tick();
            *l *= gain;
            *r *= gain;
        }
    }
}

/// Shared post-cabinet chain: DC blocker → per-sample output/calibration
/// smoothing → output gain stage.
///
/// The open path and the gate-closed cabinet-tail drain must run this exact
/// chain over every delivered frame. Advancing the DC state and both smoothers
/// during the tail keeps the transition from the last open block through the
/// drained tail (and back on reopening) continuous; applying the target gain
/// directly would jump over the ramp. Pure arithmetic: no allocation, locks,
/// I/O, logging, panics or syscalls on the RT path.
#[inline(always)]
#[expect(
    clippy::too_many_arguments,
    reason = "Post-cabinet stage binds the shared DSP state plus the output-stage telemetry/adaptive handles"
)]
fn apply_post_cabinet_stage(
    out_l: &mut [f32],
    out_r: &mut [f32],
    n: usize,
    out_mono: bool,
    dc_blocker: &mut DcBlocker,
    smoother_output_gain: &mut ParamSmoother,
    smoother_cal_out: &mut ParamSmoother,
    hysteresis: &mut DynamicHysteresis,
    rt_status: &RtStatusFlags,
    adaptive: &mut AdaptiveCompute,
    current_host_rate: u32,
) {
    use neural_amp_modeler_rs::dsp::pipeline::apply_output_stage;

    if out_mono {
        dc_blocker.process_mono(&mut out_l[..n]);
    } else {
        dc_blocker.process_stereo(&mut out_l[..n], &mut out_r[..n]);
    }

    apply_output_gain_smoothers(
        out_l,
        out_r,
        n,
        out_mono,
        smoother_output_gain,
        smoother_cal_out,
    );

    // The per-frame smoothed gains above are the only gain applied here; the
    // output stage must not multiply by the target product a second time.
    apply_output_stage(
        out_l,
        out_r,
        n,
        1.0,
        hysteresis,
        rt_status,
        out_mono,
        adaptive,
        current_host_rate,
    );
}

/// EcoSilence closed-gate path of [`run_capture_dsp_pipeline`]: resets the
/// streaming resampler, rings out any active cabinet tail (WAV IR or neural
/// `.nam`/`.namb`) through the shared post-cabinet chain, or publishes silence
/// while reporting the suppressed frame count for recording continuity.
///
/// Kept out of line so the open-path pipeline body stays compact in L1I and
/// does not share register pressure with cabinet tail-drain state.
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "Out-of-line EcoSilence closed-gate handler mirrors the pipeline's pre-borrowed RT handles"
)]
fn run_closed_eco_gate(
    n: usize,
    drain_mono: bool,
    tail_out_mono: bool,
    cab_wav_ir_stereo: bool,
    mut wav_pair: Option<&mut neural_amp_modeler_rs::dsp::cabsim::adapter::CabSimPair>,
    cab: &mut PipeCabRuntime<'_>,
    ctx: &mut DspPipelineContext<'_>,
    stream_resample: &mut StreamingResampleBuffer,
    bufs: &mut StreamingDspBuffers<'_>,
    current_host_rate: u32,
    smoother_output_gain: &mut ParamSmoother,
    smoother_cal_out: &mut ParamSmoother,
    dc_blocker: &mut DcBlocker,
    capture_tsc: u64,
    bridge_epoch: u64,
) -> PipelineResult {
    use neural_amp_modeler_rs::dsp::pipeline::write_bridge_stamped_epoch;

    stream_resample.reset();
    bufs.os_in_l[..n].fill(0.0);
    cab.dry_delay
        .process_zeros(bufs.os_in_l, bufs.os_model_l, n, drain_mono);
    // Ring out the active cabinet (WAV IR or neural .nam/.namb) while its tail
    // budget remains; the two sources are mutually exclusive.
    let tail_active = !cab.target_bypass && !cab.bypass_state.was_steady_bypassed();
    let drained_wav = if tail_active
        && let Some(ref mut pair) = wav_pair
        && pair.remaining_tail_samples() > 0
    {
        bufs.resamp_out_l[..n].fill(0.0);
        bufs.resamp_out_r[..n].fill(0.0);
        pair.drain_tail_stereo(
            &mut bufs.resamp_out_l[..n],
            &mut bufs.resamp_out_r[..n],
            Some(ctx.rt_status),
        );
        if drain_mono && !cab_wav_ir_stereo {
            bufs.resamp_out_r[..n].copy_from_slice(&bufs.resamp_out_l[..n]);
        }
        true
    } else {
        false
    };
    let drained_nam = if !drained_wav
        && tail_active
        && let Some(nam) = cab.nam_slot.as_deref_mut()
        && nam.remaining_tail_samples() > 0
    {
        let drained = nam.drain_tail(
            bufs.resamp_out_l,
            bufs.resamp_out_r,
            n,
            drain_mono,
            bufs.os_model_l,
            bufs.os_model_r,
        );
        drained > 0
    } else {
        false
    };

    if drained_wav || drained_nam {
        if !*cab.tail_draining {
            cab.tail_hysteresis.reset();
            *cab.tail_draining = true;
        }
        // The drained tail is audio and must traverse the same
        // post-cabinet chain as the open path: DC blocker, per-sample
        // output/calibration smoothing, then the output stage. This
        // keeps gain ramps and the DC free response continuous and
        // avoids applying the target multiplier on top of the ramp.
        apply_post_cabinet_stage(
            bufs.resamp_out_l,
            bufs.resamp_out_r,
            n,
            tail_out_mono,
            dc_blocker,
            smoother_output_gain,
            smoother_cal_out,
            cab.tail_hysteresis,
            ctx.rt_status,
            ctx.adaptive,
            current_host_rate,
        );
        write_bridge_stamped_epoch(
            bufs.resamp_out_l,
            bufs.resamp_out_r,
            n,
            ctx.bridge_writer.as_ref(),
            tail_out_mono,
            capture_tsc,
            bridge_epoch,
        );
        return PipelineResult {
            n_pw: n,
            silence_frames: 0,
        };
    }
    *cab.tail_draining = false;
    if let Some(ref writer) = ctx.bridge_writer {
        writer.write_silence_epoch(bridge_epoch);
    }
    // Intentional gate suppression: report the processed frame count so
    // recording can preserve temporal continuity with zero frames.
    PipelineResult {
        n_pw: 0,
        silence_frames: n,
    }
}

/// Fault path of [`run_capture_dsp_pipeline`]: the sample count disagrees with the
/// DSP scratch capacity. Raises the host-contract latch, neutralizes the output
/// scratch per the gate mode and publishes silence. Kept out of line and cold so
/// the steady-state pipeline body stays compact in the instruction cache.
#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "cold fault path threads pipeline scratch and epoch without allocating a context struct"
)]
fn capture_contract_violation(
    rt_status: &RtStatusFlags,
    bridge_writer: Option<&DspBridgeWriter>,
    gate_mode: NoiseGateMode,
    resamp_out_l: &mut [f32],
    resamp_out_r: &mut [f32],
    n: usize,
    tail_draining: &mut bool,
    bridge_epoch: u64,
) {
    rt_status.set_flag(RT_STATUS_HOST_CONTRACT_VIOLATION);
    if gate_mode == NoiseGateMode::ModernMusical {
        rt_status.clear_flag(RT_STATUS_IS_SILENT);
    } else {
        let safe_l = resamp_out_l.len().min(n);
        resamp_out_l[..safe_l].fill(0.0);
        let safe_r = resamp_out_r.len().min(n);
        resamp_out_r[..safe_r].fill(0.0);
    }
    *tail_draining = false;
    if let Some(writer) = bridge_writer {
        writer.write_silence_epoch(bridge_epoch);
    }
}

/// Executes the active capture DSP pipeline with the engine's unified noise gate
/// (EcoSilence CPU skip, ModernMusical log-domain expander or LegacyNamPlugin
/// reference parity). The detector observes `user_input_gain`-scaled input and
/// attenuation is applied post-model / pre-cabinet for every topology.
#[inline(always)]
#[expect(
    clippy::too_many_arguments,
    reason = "Unified RT DSP pipeline supporting Silence and Musical gate topologies and exclusive cab slot"
)]
pub(crate) fn run_capture_dsp_pipeline(
    samples_l: &mut [f32],
    samples_r: &mut [f32],
    n_samples: usize,
    mut ctx: DspPipelineContext<'_>,
    stream_resample: &mut StreamingResampleBuffer,
    mut bufs: StreamingDspBuffers<'_>,
    current_host_rate: u32,
    _user_input_gain_mult: f32,
    smoother_input_gain: &mut neural_amp_modeler_rs::dsp::smoother::ParamSmoother,
    smoother_output_gain: &mut neural_amp_modeler_rs::dsp::smoother::ParamSmoother,
    smoother_cal_in: &mut neural_amp_modeler_rs::dsp::smoother::ParamSmoother,
    smoother_cal_out: &mut neural_amp_modeler_rs::dsp::smoother::ParamSmoother,
    gate: &mut neural_amp_modeler_rs::dsp::noise_gate::UnifiedNoiseGate,
    dc_blocker: &mut neural_amp_modeler_rs::dsp::dc_blocker::DcBlocker,
    mut cab: PipeCabRuntime<'_>,
    capture_tsc: u64,
    bridge_epoch: u64,
) -> PipelineResult {
    use neural_amp_modeler_rs::dsp::gate::GateState;
    use neural_amp_modeler_rs::dsp::gate_flags::report_gate_flags;
    use neural_amp_modeler_rs::dsp::pipeline::{
        MAX_RESAMP_BUF, apply_input_stage, apply_input_stage_mono, run_inference_streaming,
        write_bridge_stamped_epoch,
    };

    let n = n_samples
        .min(samples_l.len())
        .min(samples_r.len())
        .min(MAX_RESAMP_BUF);
    if n != n_samples || bufs.resamp_out_l.len() < n || bufs.resamp_out_r.len() < n {
        capture_contract_violation(
            ctx.rt_status,
            ctx.bridge_writer.as_ref(),
            gate.mode(),
            bufs.resamp_out_l,
            bufs.resamp_out_r,
            n,
            cab.tail_draining,
            bridge_epoch,
        );
        return PipelineResult::default();
    }
    if n == 0 {
        *cab.tail_draining = false;
        if let Some(ref writer) = ctx.bridge_writer {
            writer.write_silence_epoch(bridge_epoch);
        }
        return PipelineResult::default();
    }

    let is_eco = gate.mode() == NoiseGateMode::EcoSilence;
    gate.ensure_sample_rate(current_host_rate);

    // Smoothed input trim first, so the gate detector sees the exact
    // post-trim / pre-calibration signal (the threshold is defined there).
    smoother_input_gain.apply_block_stereo(&mut samples_l[..n], &mut samples_r[..n]);
    // Detector: post user input gain, pre model input calibration (`cal_in`).
    gate.process_trigger(samples_l, samples_r, n, false, 1.0);
    // Model input calibration is applied after detection, also per sample, so
    // model swaps never click and calibration cannot move the gate threshold.
    smoother_cal_in.apply_block_stereo(&mut samples_l[..n], &mut samples_r[..n]);
    ctx.input_gain_mult = 1.0;

    // Take `conv_pair` upfront so `ctx` can be borrowed freely by Stages 1-2.
    let wav_pair = ctx.conv_pair.take();

    // Determine amp model external topology upfront for standalone routing:
    // - 1 -> 1 preserves dual-mono L/R (or mono mirror when L == R / !dual-mono).
    // - 1 -> 2 sums L + R (standalone APP_API rule) into left input while emitting stereo L/R.
    let (amp_in_ch, amp_out_ch) = ctx
        .active_model_l
        .as_deref()
        .map_or((1, 1), |m| (m.in_channels(), m.num_output_channels()));
    let amp_is_1to2 = amp_in_ch == 1 && amp_out_ch == 2;
    let cab_is_stereo_nam = cab
        .nam_slot
        .as_deref()
        .is_some_and(|nam| nam.is_stereo_out())
        && (!cab.target_bypass || !cab.bypass_state.was_steady_bypassed());
    // A WAV cabinet whose L/R impulse responses differ must keep its channels
    // distinct even when the amp is mono (mirroring is only valid for mono IRs).
    let cab_wav_ir_stereo = wav_pair.as_deref().is_some_and(|pair| !pair.ir_is_mono);
    let cab_output_is_stereo = cab_is_stereo_nam || cab_wav_ir_stereo;

    // Stage 1: Sanitize, input gain (+ model `cal_in`), mono hysteresis, denormal dither.
    // The legacy `DynamicHysteresis` thresholds are zeroed by the RT assembler, so
    // this stage only applies gain/mono detection; the unified gate owns gating.
    let saved_process_mono = *ctx.process_mono;
    if amp_is_1to2 {
        for (l, r) in samples_l[..n].iter_mut().zip(samples_r[..n].iter()) {
            *l += *r;
        }
        *ctx.process_mono = true;
        let _ = apply_input_stage_mono(samples_l, n, &mut ctx);
    } else {
        let _ = apply_input_stage(samples_l, samples_r, n, &mut ctx);
    }
    if is_eco {
        let gate_state = if gate.should_skip_inference() {
            GateState::Closed
        } else if gate.is_attenuating(false) {
            GateState::FadingOut
        } else {
            GateState::Open
        };
        report_gate_flags(ctx.rt_status, gate_state);
        if gate_state == GateState::Closed {
            if amp_is_1to2 {
                *ctx.process_mono = saved_process_mono;
            }
            let drain_mono = *ctx.process_mono && amp_out_ch <= 1;
            let tail_out_mono = drain_mono && !cab_output_is_stereo;
            return run_closed_eco_gate(
                n,
                drain_mono,
                tail_out_mono,
                cab_wav_ir_stereo,
                wav_pair,
                &mut cab,
                &mut ctx,
                stream_resample,
                &mut bufs,
                current_host_rate,
                smoother_output_gain,
                smoother_cal_out,
                dc_blocker,
                capture_tsc,
                bridge_epoch,
            );
        }
    }
    *cab.tail_draining = false;

    // Stage 2: Oversampling, neural inference, and output resampling.
    let n_pw = run_inference_streaming(
        samples_l,
        samples_r,
        bufs.resamp_out_l,
        bufs.resamp_out_r,
        n,
        &mut ctx,
        stream_resample,
        bufs.os_in_l,
        bufs.os_in_r,
        bufs.os_model_l,
        bufs.os_model_r,
        bufs.crossfade_scratch_l,
        bufs.crossfade_scratch_r,
    );

    let amp_out_mono = *ctx.process_mono && amp_out_ch <= 1;
    if amp_is_1to2 {
        *ctx.process_mono = saved_process_mono;
    }

    // Unified gate gain: post-model, pre-cabinet so cabinet tails ring naturally.
    gate.apply_gain(bufs.resamp_out_l, bufs.resamp_out_r, n_pw, amp_out_mono);

    // Stage 3: Exclusive Cabinet slot (WAV UPOLS or 1-in/1-out / 1-in/2-out NAM/NAMB) + constant-latency bypass.
    cab.bypass_state.process_stage(
        cab.target_bypass,
        wav_pair,
        cab.nam_slot,
        cab.dry_delay,
        bufs.os_in_l,
        bufs.os_in_r,
        bufs.resamp_out_l,
        bufs.resamp_out_r,
        bufs.os_model_l,
        bufs.os_model_r,
        n_pw,
        amp_out_mono,
        ctx.rt_status,
    );

    let out_mono = amp_out_mono && !cab_output_is_stereo;

    // Stage 3/4: shared post-cabinet chain (DC blocker → per-sample output and
    // calibration smoothing → output gain/clipping stage). The smoothed gains
    // above are the only output trim; the context's target multiplier is not
    // consumed by this stage.
    apply_post_cabinet_stage(
        bufs.resamp_out_l,
        bufs.resamp_out_r,
        n_pw,
        out_mono,
        dc_blocker,
        smoother_output_gain,
        smoother_cal_out,
        ctx.silence_hysteresis,
        ctx.rt_status,
        ctx.adaptive,
        current_host_rate,
    );

    // Stage 5: Deliver output to audio bridge.
    write_bridge_stamped_epoch(
        bufs.resamp_out_l,
        bufs.resamp_out_r,
        n_pw,
        ctx.bridge_writer.as_ref(),
        out_mono,
        capture_tsc,
        bridge_epoch,
    );

    PipelineResult {
        n_pw,
        silence_frames: 0,
    }
}
