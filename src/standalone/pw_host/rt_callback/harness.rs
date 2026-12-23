// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Offline RT swap-stress harness.
//!
//! `RtSwapHarness` reproduces, with no PipeWire daemon, the exact drain
//! sequence the capture `process()` callback executes (mirror of
//! `capture/setup.rs` closure):
//!
//! 1. GC parking-lot flush to the SPSC GC channel,
//! 2. budgeted drains — resamplers, cab-sims, `receive_commands` (scalar
//!    params + `LoadModel`), slimmable-rebuild request, slimmable model pairs,
//!    oversampling engines,
//! 3. rate synchronization (`sync_rate`),
//! 4. gain-multiplier recompute on parameter change,
//! 5. the `RESAMP_SWAP_PENDING` fail-open rollback guard,
//! 6. the full DSP pipeline (`capture_dsp_pipeline`) with the exact
//!    `DspPipelineContext`/`DspBuffers` the real callback builds.
//!
//! It owns the complete RT mutable state ([`CaptureState`]), every SPSC channel
//! (producer + consumer), the GC cascade artifacts (parking lot, dirty flag,
//! overflow buffer) and a `DspBridge` so the pipeline's writer is non-null.
//! Swap commands are injected through the producer face exactly as the main
//! thread does in production; `run_callback` then drains them inside a single
//! audio quantum, exactly as the RT thread does.
//!
//! The harness is **splittable** into its two production faces via
//! [`RtSwapHarness::into_parts`]:
//!
//! - [`SwapProducer`] — the main-thread producer face (the SPSC writers plus
//!   the shared rate signal). It counts every push (`attempted`/`enqueued`/
//!   `dropped`) so a concurrency-throughput harness can account for command
//!   loss through the bounded production ring.
//! - [`SwapRtSide`] — the RT side (consumers, `CaptureState`, GC cascade, DSP
//!   bridge). Its `run_callback_accounted` returns the per-quantum swap
//!   accounting (`applied`/`pops`/`commands_remaining`).
//!
//! This is the substrate for concurrency/soak and zero-allocation heap-audit
//! gates and for production-SPSC throughput measurement (no global mutex on the
//! measured path). It is compiled only under `feature = "testing"`.

use crate::standalone::cli::GateConfig;
use crate::standalone::pw_host::capture::state::{CaptureState, RtHostChannels};
use crate::standalone::pw_host::rt_callback::{
    PrologueOutcome, cabsim_swap_drain, os_swap_drain, resampler_swap_drain, rt_quantum_prologue,
    slimmable_swap_drain,
};
use neural_amp_modeler_rs::common::diagnostics::SystemSnapshot;
use neural_amp_modeler_rs::common::spsc::{
    CabSimSwapPayload, GcItem, ParamPayload, ResamplerSwapPayload, RtStatusFlags, RtSwapDrain,
    SlimModelPair, setup_spsc,
};
use neural_amp_modeler_rs::dsp::cabsim::adapter::CabSimPair;
use neural_amp_modeler_rs::dsp::gate::GateParams;
use neural_amp_modeler_rs::dsp::oversample::{OsEnginePair, OversampleEngine, OversampleFactor};
use neural_amp_modeler_rs::dsp::pipeline::{
    BridgeRef, DspBridge, DspBridgeReader, DspBridgeWriter, MAX_RESAMP_BUF,
};
use neural_amp_modeler_rs::dsp::resampler::NamResampler;
use neural_amp_modeler_rs::dsp::resampling::StreamingResampleBuffer;
use neural_amp_modeler_rs::models::StaticModel;

use rtrb::{Consumer, Producer};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Maximum oversampled buffer size: `MAX_RESAMP_BUF × 4` (for X4 oversampling).
const MAX_OS_BUF: usize = MAX_RESAMP_BUF * 4;

/// Per-quantum swap accounting returned by [`SwapRtSide::run_callback_accounted`].
///
/// The concurrency-throughput harness records, per callback, how many
/// structural swaps were actually applied, how many payloads the drains
/// consumed (param vs structural channels) and how many commands are still
/// queued/parked after the quantum — the full swap accounting required by the
/// contract. The producer-side attempt counters (`attempted`/`enqueued`/`dropped`)
/// live in [`SwapProducer`].
#[derive(Debug, Clone, Copy, Default)]
pub struct CallbackAccounting {
    /// Valid output frames produced by the DSP pipeline (`0` when the quantum
    /// was skipped, e.g. a resampler swap is pending).
    pub n_pw: usize,
    /// Structural swaps installed during this quantum (shared structural budget).
    pub structural_applied: usize,
    /// `ParamPayload` payloads popped from the param SPSC this quantum.
    pub param_pops: usize,
    /// Structural payloads popped from the resampler/cabsim/slimmable/OS SPSC
    /// channels this quantum. Ring-pop lower bound: payloads parked in
    /// deferred slots are resolved without a ring pop and are reflected in
    /// `structural_applied` instead.
    pub structural_pops: usize,
    /// Commands still queued or parked after this quantum ([`SwapRtSide::commands_pending`]).
    pub commands_remaining: usize,
}

/// Main-thread producer face of the swap harness (production SPSC writers).
///
/// This handle is movable to a separate producer thread with **no global
/// mutex** — it mirrors the production single-writer main thread, pushing
/// commands through the same bounded ring buffers the real `process()`
/// callback drains. Every push is counted (`attempted`/`enqueued`/`dropped`)
/// so the throughput harness can prove full swap accounting.
pub struct SwapProducer {
    param_producer: Producer<ParamPayload>,
    resampler_producer: Producer<Box<ResamplerSwapPayload>>,
    cabsim_producer: Producer<Box<CabSimSwapPayload>>,
    slimmable_producer: Producer<Box<SlimModelPair>>,
    os_producer: Producer<Box<OsEnginePair>>,
    shared_target_rate: Arc<AtomicU32>,
    rt_status: Arc<RtStatusFlags>,
    /// Total push attempts (every `push_*` call).
    attempted: AtomicU64,
    /// Successful pushes (command entered the SPSC ring).
    enqueued: AtomicU64,
    /// Rejected pushes (ring full — the bounded channel dropped the command).
    dropped: AtomicU64,
}

impl SwapProducer {
    fn count_push<T>(&self, result: Result<(), rtrb::PushError<T>>) {
        self.attempted.fetch_add(1, Ordering::Relaxed);
        if result.is_ok() {
            self.enqueued.fetch_add(1, Ordering::Relaxed);
        } else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Pushes a `LoadModel` command (both channels transported atomically).
    pub fn push_load_model(
        &mut self,
        model_l: Option<Box<StaticModel>>,
        model_r: Option<Box<StaticModel>>,
        input_mult_adj: f32,
        output_mult_adj: f32,
        sample_rate: u32,
    ) {
        let result = self.param_producer.push(ParamPayload::LoadModel {
            model_l,
            model_r,
            input_mult_adj,
            output_mult_adj,
            sample_rate,
        });
        self.count_push(result);
    }

    /// Pushes a scalar input-gain command (latest-wins coalescing).
    pub fn push_input_gain(&mut self, mult: f32) {
        let result = self.param_producer.push(ParamPayload::InputGain(mult));
        self.count_push(result);
    }

    /// Pushes a scalar output-gain command (latest-wins coalescing).
    pub fn push_output_gain(&mut self, mult: f32) {
        let result = self.param_producer.push(ParamPayload::OutputGain(mult));
        self.count_push(result);
    }

    /// Pushes a gate-configuration command.
    pub fn push_gate(&mut self, params: GateParams) {
        let result = self.param_producer.push(ParamPayload::GateConfig(params));
        self.count_push(result);
    }

    /// Pushes an atomic slimmable L/R pair.
    pub fn push_slimmable(
        &mut self,
        generation: u64,
        channels: usize,
        l: Box<StaticModel>,
        r: Option<Box<StaticModel>>,
    ) {
        let pair = Box::new(SlimModelPair::new(generation, channels, Some(l), r));
        self.attempted.fetch_add(1, Ordering::Relaxed);
        if self.slimmable_producer.push(pair).is_ok() {
            self.enqueued.fetch_add(1, Ordering::Relaxed);
        } else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Pushes a cab-sim pair with current requested_cabsim_generation; `None`
    /// clears/bypasses the cab-sim.
    pub fn push_cabsim(&mut self, pair: Option<Box<CabSimPair>>) {
        let generation = self
            .rt_status
            .requested_cabsim_generation
            .load(Ordering::Acquire);
        self.push_cabsim_with_gen(generation, pair);
    }

    /// Pushes a cab-sim pair with explicit generation timestamp.
    pub fn push_cabsim_with_gen(&mut self, generation: u64, pair: Option<Box<CabSimPair>>) {
        let result = self
            .cabsim_producer
            .push(Box::new(CabSimSwapPayload::new(generation, pair)));
        self.count_push(result);
    }

    /// Pushes an oversampling engine pair stamped with current requested OS generation.
    pub fn push_os_pair(&mut self, l: OversampleEngine, r: OversampleEngine) {
        let generation = self
            .rt_status
            .requested_os_generation
            .load(Ordering::Acquire);
        self.push_os_with_gen(generation, l, r);
    }

    /// Pushes an oversampling engine pair with explicit generation timestamp.
    pub fn push_os_with_gen(&mut self, generation: u64, l: OversampleEngine, r: OversampleEngine) {
        let result = self.os_producer.push(Box::new(OsEnginePair::new(
            generation,
            Box::new(l),
            Box::new(r),
        )));
        self.count_push(result);
    }

    /// Requests a resampler renegotiation and delivers the rebuilt resampler.
    ///
    /// Mirrors the main-thread protocol: the RT side raises
    /// `RT_STATUS_RESAMP_SWAP_PENDING` (+ generation bump via `sync_rate`),
    /// this pushes a generation-stamped envelope, and the next `run_callback`
    /// drains and installs it, clearing the pending flag.
    pub fn request_resampler_swap(&mut self, host_rate: u32, nam_rate: u32) -> anyhow::Result<()> {
        let generation = self
            .rt_status
            .requested_rate_generation
            .load(Ordering::Acquire);
        let resampler = Box::new(NamResampler::new(host_rate, nam_rate)?);
        let stream = Box::new(StreamingResampleBuffer::new(
            host_rate,
            nam_rate,
            MAX_RESAMP_BUF,
        )?);
        let result = self
            .resampler_producer
            .push(Box::new(ResamplerSwapPayload::new(
                generation, resampler, stream,
            )));
        self.count_push(result);
        Ok(())
    }

    /// Publishes a detected host rate so `sync_rate` requests a rebuild.
    pub fn publish_host_rate(&mut self, rate: u32) {
        self.shared_target_rate.store(rate, Ordering::Release);
    }

    /// Total push attempts made through this producer face.
    pub fn attempted(&self) -> u64 {
        self.attempted.load(Ordering::Relaxed)
    }

    /// Successful pushes (commands enqueued into the SPSC rings).
    pub fn enqueued(&self) -> u64 {
        self.enqueued.load(Ordering::Relaxed)
    }

    /// Rejected pushes (ring full — bounded channel dropped the command).
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// RT side of the split harness: the complete RT mutable state plus the SPSC
/// consumers and the GC cascade — exclusively owned by the audio thread.
pub struct SwapRtSide {
    /// The complete RT mutable state (models, resampler, OS, cab-sim, gains,
    /// gate, hysteresis, adaptive, engine swap drains, working buffers).
    pub state: CaptureState,
    pub channels: RtHostChannels,
    pub gc_consumer: Consumer<GcItem>,
    pub parking_lot: [Option<GcItem>; 16],
    pub parking_lot_dirty: AtomicBool,
    pub rt_status: Arc<RtStatusFlags>,
    pub stream_status: Arc<crate::standalone::pw_host::StreamStatusFlags>,
    /// Raw pointer to the harness-owned `DspBridge` allocation.
    ///
    /// Stored as `NonNull` (not `Box`) so the RT writer and the playback reader
    /// both derive their pointers from the same place without ever
    /// materializing `&mut DspBridge` — which would invalidate the reader's
    /// provenance under Stacked/Tree Borrows. Ownership is reclaimed exactly
    /// once by [`Drop`]; callers must join/stop the RT thread before dropping
    /// this side (see the `RtSwapHarness` constructors).
    pub bridge: NonNull<DspBridge>,
    /// Last host rate applied by `run_callback`.
    current_host_rate: u32,
    /// `n_pw` of the most recent `run_callback` (valid output frames).
    last_n_pw: usize,
}

// SAFETY: `SwapRtSide` is the exclusive RT owner of the bridge allocation.
// `NonNull<DspBridge>` is `!Send` only because raw pointers have no automatic
// thread-safety story; the allocation itself has no thread affinity and every
// other field was already `Send` when the bridge was a `Box<DspBridge>`.
// Moving the side to the audio thread (or into a `Mutex` split harness) keeps
// the single-writer/single-reader contract, and `Drop` reclaims the allocation
// on whichever thread ends up owning it.
unsafe impl Send for SwapRtSide {}

impl Drop for SwapRtSide {
    fn drop(&mut self) {
        // SAFETY: `self.bridge` was produced by `Box::into_raw(DspBridge::new_boxed())`
        // in `RtSwapHarness::new_with_gate_config` and is reclaimed exactly
        // once here. The harness contract requires the RT thread to be joined
        // before this side is dropped; after that no writer/reader aliases the
        // allocation.
        unsafe { drop(Box::from_raw(self.bridge.as_ptr())) };
    }
}

impl SwapRtSide {
    fn configure_production_stages(&mut self, host_rate: u32) {
        self.state.dc_blocker.set_params_off_rt(
            f64::from(host_rate),
            neural_amp_modeler_rs::dsp::dc_blocker::DC_BLOCKER_DEFAULT_CUTOFF_HZ,
        );
        self.state.dc_blocker.set_enabled(true);
        self.state.dc_blocker.reset();
        self.state.smoother_input_gain = neural_amp_modeler_rs::dsp::smoother::ParamSmoother::new(
            self.state.user_input_gain_mult,
            host_rate as f32,
            20.0,
        );
        self.state.smoother_output_gain = neural_amp_modeler_rs::dsp::smoother::ParamSmoother::new(
            self.state.user_output_gain_mult,
            host_rate as f32,
            20.0,
        );
        self.state.smoother_cal_in =
            neural_amp_modeler_rs::dsp::smoother::ParamSmoother::new(1.0, host_rate as f32, 20.0);
        self.state.smoother_cal_out =
            neural_amp_modeler_rs::dsp::smoother::ParamSmoother::new(1.0, host_rate as f32, 20.0);
    }

    /// Executes the canonical real-time prologue directly, returning the outcome.
    #[inline(always)]
    pub fn run_prologue(&mut self) -> PrologueOutcome {
        rt_quantum_prologue(
            &mut self.state,
            &mut self.channels,
            &mut self.parking_lot,
            &self.parking_lot_dirty,
            &self.rt_status,
        )
    }

    /// Executes one audio quantum: delegates the canonical RT prologue (GC flush,
    /// all budgeted drains, rate sync, gain recompute, pending-resampler rollback guard)
    /// to [`rt_quantum_prologue`], followed by the full DSP pipeline.
    ///
    /// `in_l`/`in_r` are the host input channels (processed in place by the
    /// pipeline); `n` is the frame count. Returns `n_pw` — the number of
    /// processed samples available in [`Self::out_l`]/[`Self::out_r`], or `0`
    /// when the callback was skipped (e.g. a resampler swap is in flight).
    ///
    /// This is the plain quantum used by the RT measurement gates (deadline,
    /// jitter, soak, endurance): the instruction profile mirrors the real
    /// callback exactly — no accounting reads. Use
    /// [`Self::run_callback_accounted`] only where the per-quantum swap
    /// accounting is actually consumed.
    ///
    /// Zero heap allocations: mirrors the real callback exactly.
    pub fn run_callback(&mut self, in_l: &mut [f32], in_r: &mut [f32], n: usize) -> usize {
        let outcome = self.run_prologue();

        let PrologueOutcome::Proceed {
            current_host_rate, ..
        } = outcome
        else {
            self.last_n_pw = 0;
            return 0;
        };

        self.current_host_rate = current_host_rate;
        let n_pw = self.process_dsp(in_l, in_r, n, current_host_rate);
        self.state.frame_count = self.state.frame_count.wrapping_add(1);
        self.last_n_pw = n_pw;
        n_pw
    }

    /// Same quantum as [`Self::run_callback`] but also returns the per-quantum
    /// swap accounting. Delegates the entire prologue to [`rt_quantum_prologue`],
    /// capturing ring-pop occupancy deltas around it.
    ///
    /// Only used where the accounting is consumed (the production-SPSC
    /// throughput gate) — the RT measurement gates keep using the plain
    /// [`Self::run_callback`] so their instruction profile stays a mirror of
    /// the production callback.
    pub fn run_callback_accounted(
        &mut self,
        in_l: &mut [f32],
        in_r: &mut [f32],
        n: usize,
    ) -> CallbackAccounting {
        let resamp_before = self
            .state
            .resampler_drain
            .as_ref()
            .map_or(0, RtSwapDrain::ring_occupied);
        let cabsim_before = self
            .state
            .cabsim_drain
            .as_ref()
            .map_or(0, RtSwapDrain::ring_occupied);
        let slimmable_before = self
            .state
            .slimmable_drain
            .as_ref()
            .map_or(0, RtSwapDrain::ring_occupied);
        let cab_nam_before = self
            .state
            .cab_nam_consumer
            .as_ref()
            .map_or(0, rtrb::Consumer::slots);
        let os_before = self
            .state
            .os_drain
            .as_ref()
            .map_or(0, RtSwapDrain::ring_occupied);

        let outcome = self.run_prologue();

        let resamp_after = self
            .state
            .resampler_drain
            .as_ref()
            .map_or(0, RtSwapDrain::ring_occupied);
        let cabsim_after = self
            .state
            .cabsim_drain
            .as_ref()
            .map_or(0, RtSwapDrain::ring_occupied);
        let slimmable_after = self
            .state
            .slimmable_drain
            .as_ref()
            .map_or(0, RtSwapDrain::ring_occupied);
        let cab_nam_after = self
            .state
            .cab_nam_consumer
            .as_ref()
            .map_or(0, rtrb::Consumer::slots);
        let os_after = self
            .state
            .os_drain
            .as_ref()
            .map_or(0, RtSwapDrain::ring_occupied);

        let structural_pops = resamp_before
            .saturating_sub(resamp_after)
            .saturating_add(cabsim_before.saturating_sub(cabsim_after))
            .saturating_add(cab_nam_before.saturating_sub(cab_nam_after))
            .saturating_add(slimmable_before.saturating_sub(slimmable_after))
            .saturating_add(os_before.saturating_sub(os_after));

        let current_host_rate = outcome.current_host_rate();
        self.current_host_rate = current_host_rate;

        let PrologueOutcome::Proceed {
            structural_applied,
            param_pops,
            ..
        } = outcome
        else {
            self.last_n_pw = 0;
            return CallbackAccounting {
                n_pw: 0,
                structural_applied: outcome.structural_applied(),
                param_pops: outcome.param_pops(),
                structural_pops,
                commands_remaining: self.commands_pending_count(),
            };
        };

        let n_pw = self.process_dsp(in_l, in_r, n, current_host_rate);
        self.state.frame_count = self.state.frame_count.wrapping_add(1);
        self.last_n_pw = n_pw;

        CallbackAccounting {
            n_pw,
            structural_applied,
            param_pops,
            structural_pops,
            commands_remaining: self.commands_pending_count(),
        }
    }

    /// Runs `capture_dsp_pipeline` with the exact context/buffers the real
    /// capture callback builds (see `capture/setup.rs` lines 301-334).
    fn process_dsp(&mut self, in_l: &mut [f32], in_r: &mut [f32], n: usize, rate: u32) -> usize {
        // SAFETY: `self.bridge` points to the harness-owned allocation, which
        // outlives this call; no whole-struct reference is materialized, so the
        // playback reader's provenance stays valid.
        let bridge_ref = unsafe { BridgeRef::new(self.bridge.as_ptr()) };
        // SAFETY: `harness` drives a single sequential writer on `self.bridge`.
        let Some(writer) = (unsafe { DspBridgeWriter::from_ref(bridge_ref) }) else {
            return 0;
        };

        let rt_view = self.state.split_rt();
        let plan = super::assemble_rt_dsp(rt_view, &self.rt_status, Some(writer), rate);
        let super::RtDspParts {
            context,
            buffers,
            cab,
            stream_resample,
            user_input_gain_mult,
            smoother_input_gain,
            smoother_output_gain,
            smoother_cal_in,
            smoother_cal_out,
            gate,
            dc_blocker,
            ..
        } = plan;
        super::pipeline::run_capture_dsp_pipeline(
            in_l,
            in_r,
            n,
            context,
            stream_resample,
            buffers,
            rate,
            user_input_gain_mult,
            smoother_input_gain,
            smoother_output_gain,
            smoother_cal_in,
            smoother_cal_out,
            gate,
            dc_blocker,
            cab,
            crate::standalone::rt_setup::rdtsc_nanos(),
        )
        .n_pw
    }

    /// Drains and drops the GC channel and overflow ring (main-thread side).
    /// Returns the number of retired items — a progress signal that swaps
    /// actually cascade.
    pub fn consume_gc(&mut self) -> usize {
        let mut count = 0;
        while self.gc_consumer.pop().is_ok() {
            count += 1;
        }
        for item in self.channels.gc_overflow.drain(&self.rt_status) {
            drop(item);
            count += 1;
        }
        count
    }

    /// Processed left output buffer from the latest callback.
    pub fn out_l(&self) -> &[f32] {
        let n = self.last_n_pw.min(MAX_RESAMP_BUF);
        &self.state.resamp_out_l[..n]
    }

    /// Processed right output buffer from the latest callback.
    pub fn out_r(&self) -> &[f32] {
        let n = self.last_n_pw.min(MAX_RESAMP_BUF);
        &self.state.resamp_out_r[..n]
    }

    /// Frame count produced by the latest callback (`<= MAX_RESAMP_BUF`).
    pub fn current_n_pw(&self) -> usize {
        self.last_n_pw.min(MAX_RESAMP_BUF)
    }

    /// Active left-channel neural model, if loaded.
    pub fn active_model_l(&self) -> Option<&StaticModel> {
        self.state.active_model_l.as_deref()
    }

    /// Active right-channel neural model, if loaded.
    pub fn active_model_r(&self) -> Option<&StaticModel> {
        self.state.active_model_r.as_deref()
    }

    /// Active stereo WAV IR cabinet simulator, if loaded.
    pub fn active_cabsim(&self) -> Option<&CabSimPair> {
        self.state.active_cabsim.as_deref()
    }

    /// Active neural cabinet runtime slot, if loaded.
    pub fn active_cab_nam(&self) -> Option<&crate::standalone::cabinet::CabNamSlot> {
        self.state.active_cab_nam.as_ref()
    }

    /// Whether capture DSP currently runs in mono mode.
    pub fn process_mono(&self) -> bool {
        self.state.process_mono
    }

    /// Effective linear input gain multiplier applied before inference.
    pub fn input_gain_mult(&self) -> f32 {
        self.state.input_gain_mult
    }

    /// Effective linear output gain multiplier applied after inference.
    pub fn output_gain_mult(&self) -> f32 {
        self.state.output_gain_mult
    }

    /// Shared real-time telemetry and status flags observed by this harness.
    pub fn rt_status(&self) -> &RtStatusFlags {
        &self.rt_status
    }

    /// Total frames processed across callbacks since initialization.
    pub fn frame_count(&self) -> u32 {
        self.state.frame_count
    }

    /// Current host sample rate in Hz configured on this harness.
    pub fn current_host_rate(&self) -> u32 {
        self.current_host_rate
    }

    /// Active noise-gate topology (`Silence` or `Musical`).
    pub fn gate_mode(&self) -> crate::standalone::cli::GateMode {
        self.state.gate_mode
    }

    /// Whether the musical expander is currently attenuating the active signal.
    pub fn musical_gate_attenuating(&self) -> bool {
        self.state.gate.is_attenuating(self.state.process_mono)
    }

    /// Updates the active noise-gate topology (`Silence` or `Musical`) and threshold state.
    pub fn configure_gate_mode(&mut self, gate_mode: crate::standalone::cli::GateMode) {
        self.state.configure_gate_mode(gate_mode);
    }

    /// Number of retired items currently parked or waiting on the SPSC GC ring.
    pub fn gc_pending(&self) -> usize {
        self.parking_lot.iter().filter(|s| s.is_some()).count() + self.gc_consumer.slots()
    }

    /// Number of retired items still queued for off-RT disposal, including
    /// both the SPSC GC channel and the 16-slot parking lot.
    pub fn gc_in_flight(&self) -> usize {
        self.gc_pending()
    }

    /// `true` while any structural/scalar command is still queued or parked —
    /// the RT callback has not yet finished absorbing the current burst.
    pub fn commands_pending(&self) -> bool {
        !self.channels.param_consumer.is_empty()
            || self
                .state
                .resampler_drain
                .as_ref()
                .is_some_and(|d| !d.is_empty())
            || self
                .state
                .cabsim_drain
                .as_ref()
                .is_some_and(|d| !d.is_empty())
            || self
                .state
                .slimmable_drain
                .as_ref()
                .is_some_and(|d| !d.is_empty())
            || self
                .state
                .cab_nam_consumer
                .as_ref()
                .is_some_and(|c| !c.is_empty())
            || self.state.os_drain.as_ref().is_some_and(|d| !d.is_empty())
            || self.state.deferred_model.is_some()
            || self
                .state
                .resampler_drain
                .as_ref()
                .is_some_and(RtSwapDrain::has_deferred)
            || self
                .state
                .cabsim_drain
                .as_ref()
                .is_some_and(RtSwapDrain::has_deferred)
            || self
                .state
                .slimmable_drain
                .as_ref()
                .is_some_and(RtSwapDrain::has_deferred)
            || self
                .state
                .os_drain
                .as_ref()
                .is_some_and(RtSwapDrain::has_deferred)
            || self.parking_lot_dirty.load(Ordering::Acquire)
    }

    /// Number of commands still queued or parked (the numeric form of
    /// [`Self::commands_pending`]) — queued SPSC payloads plus deferred slots,
    /// plus the parking-lot dirty latch.
    pub fn commands_pending_count(&self) -> usize {
        self.channels.param_consumer.slots()
            + self
                .state
                .resampler_drain
                .as_ref()
                .map_or(0, RtSwapDrain::ring_occupied)
            + self
                .state
                .cabsim_drain
                .as_ref()
                .map_or(0, RtSwapDrain::ring_occupied)
            + self
                .state
                .slimmable_drain
                .as_ref()
                .map_or(0, RtSwapDrain::ring_occupied)
            + self
                .state
                .cab_nam_consumer
                .as_ref()
                .map_or(0, rtrb::Consumer::slots)
            + self
                .state
                .os_drain
                .as_ref()
                .map_or(0, RtSwapDrain::ring_occupied)
            + usize::from(self.state.deferred_model.is_some())
            + usize::from(
                self.state
                    .resampler_drain
                    .as_ref()
                    .is_some_and(RtSwapDrain::has_deferred),
            )
            + usize::from(
                self.state
                    .cabsim_drain
                    .as_ref()
                    .is_some_and(RtSwapDrain::has_deferred),
            )
            + usize::from(
                self.state
                    .slimmable_drain
                    .as_ref()
                    .is_some_and(RtSwapDrain::has_deferred),
            )
            + usize::from(
                self.state
                    .os_drain
                    .as_ref()
                    .is_some_and(RtSwapDrain::has_deferred),
            )
            + usize::from(self.parking_lot_dirty.load(Ordering::Acquire))
    }

    /// The shared RT status flags (main-thread read face for gates).
    pub fn rt_status_arc(&self) -> Arc<RtStatusFlags> {
        Arc::clone(&self.rt_status)
    }

    /// The stream status flags (latency snapshot).
    pub fn stream_status(&self) -> &Arc<crate::standalone::pw_host::StreamStatusFlags> {
        &self.stream_status
    }

    /// Returns a playback-side reader for the harness's internal `DspBridge`.
    ///
    /// Allows soak/heap-audit tests to exercise the lock-free bridge read path
    /// (capture writes → playback reads) without a live PipeWire graph.
    /// The reader only performs atomic reads; the bridge outlives the harness.
    pub fn bridge_reader(&self) -> DspBridgeReader {
        // SAFETY: `self.bridge` points to the harness-owned allocation that
        // outlives this reader. `DspBridgeReader` only performs read accesses
        // synchronized by the bridge atomics, and the raw pointer never comes
        // from a shared reference (no `&DspBridge` provenance to invalidate).
        unsafe { DspBridgeReader::new(self.bridge.as_ptr()) }
    }

    /// Returns a capture-side writer for the harness's internal `DspBridge`.
    ///
    /// Intended for benchmarks that isolate the bridge publish/delivery stages:
    /// the caller must remain single-threaded and must not invoke
    /// [`Self::run_callback`] while the returned writer is alive, preserving
    /// the single-producer SPSC contract.
    pub fn bridge_writer(&self) -> DspBridgeWriter {
        // SAFETY: `self.bridge` points to the harness-owned allocation that
        // outlives this writer. No other writer exists while the caller owns
        // this handle; `run_callback` must not run concurrently (documented
        // single-producer contract).
        unsafe { DspBridgeWriter::new(self.bridge.as_ptr()) }
    }

    /// Changes the model's active NAM rate (drives `current_nam_rate`).
    pub fn set_nam_rate(&mut self, rate: u32) {
        self.state.current_nam_rate = rate;
        if let Some(status) = &self.state.stream_status {
            status
                .applied_nam_rate
                .store(rate, std::sync::atomic::Ordering::Release);
        }
    }

    /// Maximum working-buffer length for input slices (the pipeline clamps to
    /// `MAX_RESAMP_BUF` anyway).
    pub const MAX_BUF: usize = MAX_RESAMP_BUF;

    /// Oversampled working-buffer length.
    pub const MAX_OS_BUF: usize = MAX_OS_BUF;
}

/// Offline RT swap-stress harness — full drain sequence + DSP in one quantum.
///
/// Thin wrapper over the two production faces (`SwapProducer` + `SwapRtSide`).
/// Single-threaded callers keep the single-handle API; concurrency-throughput
/// tests split it via [`RtSwapHarness::into_parts`] to remove the global mutex
/// from the measured path.
pub struct RtSwapHarness {
    producer: SwapProducer,
    rt: SwapRtSide,
}

impl RtSwapHarness {
    /// Builds a harness pre-configured for `host_rate` ↔ `nam_rate` (both
    /// rates already consistent, so the first `run_callback` processes
    /// immediately without a resampler renegotiation) with the default gate
    /// enabled (`-70 dB` open, `-80 dB` Schmitt close).
    pub fn new(host_rate: u32, nam_rate: u32) -> anyhow::Result<Self> {
        Self::new_with_gate_config(host_rate, nam_rate, GateConfig::default_on())
    }

    /// Builds a harness pre-configured for `host_rate` ↔ `nam_rate` (both
    /// rates already consistent, so the first `run_callback` processes
    /// immediately without a resampler renegotiation) with custom
    /// `gate_enabled`. The boolean is retained as a convenience for existing
    /// RT tests and maps to [`GateConfig::default_on`] / [`GateConfig::Off`];
    /// parametric tests should prefer [`RtSwapHarness::new_with_gate_config`]
    /// to exercise arbitrary [`GateConfig`] variants (custom dBFS thresholds,
    /// hysteresis floor, disabled).
    pub fn new_with_gate(
        host_rate: u32,
        nam_rate: u32,
        gate_enabled: bool,
    ) -> anyhow::Result<Self> {
        let gate_config = if gate_enabled {
            GateConfig::default_on()
        } else {
            GateConfig::Off
        };
        Self::new_with_gate_config(host_rate, nam_rate, gate_config)
    }

    /// Builds a harness with an explicit `GateConfig` and `GateMode`.
    pub fn new_with_gate_config_and_mode(
        host_rate: u32,
        nam_rate: u32,
        gate_config: GateConfig,
        gate_mode: crate::standalone::cli::GateMode,
    ) -> anyhow::Result<Self> {
        let mut harness = Self::new_with_gate_config(host_rate, nam_rate, gate_config)?;
        harness.rt.configure_gate_mode(gate_mode);
        Ok(harness)
    }

    /// Builds a harness with production DSP defaults while keeping explicit
    /// gate configuration: the 5 Hz DC blocker is enabled and input, output,
    /// calibration, and output-calibration smoothers use the production 20 Hz
    /// ramp. Resampler rates are already consistent for `host_rate`/`nam_rate`.
    pub fn new_production_defaults(
        host_rate: u32,
        nam_rate: u32,
        gate_config: GateConfig,
        gate_mode: crate::standalone::cli::GateMode,
    ) -> anyhow::Result<Self> {
        let mut harness =
            Self::new_with_gate_config_and_mode(host_rate, nam_rate, gate_config, gate_mode)?;
        harness.rt.configure_production_stages(host_rate);
        Ok(harness)
    }

    /// Builds a harness pre-configured for `host_rate` ↔ `nam_rate` (both
    /// rates already consistent, so the first `run_callback` processes
    /// immediately without a resampler renegotiation) with an explicit
    /// [`GateConfig`] — the parametric entry point for RT tests that need
    /// custom threshold variants without re-implementing the construction
    /// sequence around `CaptureState::init`.
    pub fn new_with_gate_config(
        host_rate: u32,
        nam_rate: u32,
        gate_config: GateConfig,
    ) -> anyhow::Result<Self> {
        let sys = SystemSnapshot::capture();
        let mut state = CaptureState::init(&sys, OversampleFactor::Off, gate_config);
        // The RT-swap harness validates bit-exact model/IR baselines, not the
        // optional 5 Hz conditioning stage; disable it so direct-convolution
        // references remain comparable. Production initializes it from
        // `--dc-blocker`.
        state.dc_blocker.set_enabled(false);
        // Structural RT tests assert immediate gain application; use alpha = 1
        // in the harness. Production keeps the 20 Hz ramp.
        state.smoother_input_gain = neural_amp_modeler_rs::dsp::smoother::ParamSmoother::new(
            state.user_input_gain_mult,
            host_rate as f32,
            0.0,
        );
        state.smoother_output_gain = neural_amp_modeler_rs::dsp::smoother::ParamSmoother::new(
            state.user_output_gain_mult,
            host_rate as f32,
            0.0,
        );
        state.smoother_cal_in =
            neural_amp_modeler_rs::dsp::smoother::ParamSmoother::new(1.0, host_rate as f32, 0.0);
        state.smoother_cal_out =
            neural_amp_modeler_rs::dsp::smoother::ParamSmoother::new(1.0, host_rate as f32, 0.0);
        state.resampler = Box::new(NamResampler::new(host_rate, nam_rate)?);
        state.stream = Box::new(StreamingResampleBuffer::new(
            host_rate,
            nam_rate,
            MAX_RESAMP_BUF,
        )?);
        state.current_nam_rate = nam_rate;
        state.shared_target_rate = Arc::new(std::sync::atomic::AtomicU32::new(host_rate));

        // Preallocate OS scratch buffers to MAX_OS_BUF so RT swaps to X2/X4 succeed without reallocation.
        state.os_in_l = vec![0.0f32; MAX_OS_BUF].into_boxed_slice();
        state.os_in_r = vec![0.0f32; MAX_OS_BUF].into_boxed_slice();
        state.os_model_l = vec![0.0f32; MAX_OS_BUF].into_boxed_slice();
        state.os_model_r = vec![0.0f32; MAX_OS_BUF].into_boxed_slice();

        let stream_status = Arc::new(crate::standalone::pw_host::StreamStatusFlags::new());
        stream_status.update_resampler_latency(state.stream.latency_samples());
        stream_status
            .applied_nam_rate
            .store(nam_rate, std::sync::atomic::Ordering::Release);
        state.stream_status = Some(Arc::clone(&stream_status));

        let spsc = setup_spsc(neural_amp_modeler_rs::common::spsc::SPSC_CAPACITY)?;
        // Dedicated swap channels live inside the engine `RtSwapDrain`s.
        state.resampler_drain = Some(resampler_swap_drain(spsc.resampler_consumer));
        state.cabsim_drain = Some(cabsim_swap_drain(spsc.cabsim_consumer));
        state.slimmable_drain = Some(slimmable_swap_drain(spsc.slimmable_consumer));
        state.os_drain = Some(os_swap_drain(spsc.os_consumer));

        let bridge = NonNull::new(Box::into_raw(DspBridge::new_boxed()))
            .expect("DspBridge::new_boxed must return a non-null allocation");

        let producer = SwapProducer {
            param_producer: spsc.param_producer,
            resampler_producer: spsc.resampler_producer,
            cabsim_producer: spsc.cabsim_producer,
            slimmable_producer: spsc.slimmable_producer,
            os_producer: spsc.os_producer,
            shared_target_rate: Arc::clone(&state.shared_target_rate),
            rt_status: Arc::clone(&spsc.rt_status),
            attempted: AtomicU64::new(0),
            enqueued: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        };
        let rt = SwapRtSide {
            state,
            channels: RtHostChannels {
                param_consumer: spsc.param_consumer,
                gc_producer: spsc.gc_producer,
                gc_overflow: spsc.gc_overflow,
            },
            gc_consumer: spsc.gc_consumer,
            parking_lot: Default::default(),
            parking_lot_dirty: AtomicBool::new(false),
            rt_status: spsc.rt_status,
            stream_status: Arc::clone(&stream_status),
            bridge,
            current_host_rate: host_rate,
            last_n_pw: 0,
        };

        Ok(Self { producer, rt })
    }

    /// Splits the harness into its two production faces.
    ///
    /// The producer face moves to the main-thread side (single writer, exact
    /// production SPSC protocol); the RT side is exclusively owned by the audio
    /// thread. No global mutex guards the measured path.
    pub fn into_parts(self) -> (SwapProducer, SwapRtSide) {
        (self.producer, self.rt)
    }

    // ── Producer face (main-thread side) ────────────────────────────────────

    /// Pushes a `LoadModel` command (both channels transported atomically).
    pub fn push_load_model(
        &mut self,
        model_l: Option<Box<StaticModel>>,
        model_r: Option<Box<StaticModel>>,
        input_mult_adj: f32,
        output_mult_adj: f32,
        sample_rate: u32,
    ) {
        self.producer.push_load_model(
            model_l,
            model_r,
            input_mult_adj,
            output_mult_adj,
            sample_rate,
        );
    }

    /// Pushes a scalar input-gain command (latest-wins coalescing).
    pub fn push_input_gain(&mut self, mult: f32) {
        self.producer.push_input_gain(mult);
    }

    /// Pushes a scalar output-gain command (latest-wins coalescing).
    pub fn push_output_gain(&mut self, mult: f32) {
        self.producer.push_output_gain(mult);
    }

    /// Pushes a gate-configuration command.
    pub fn push_gate(&mut self, params: GateParams) {
        self.producer.push_gate(params);
    }

    /// Pushes an atomic slimmable L/R pair.
    pub fn push_slimmable(
        &mut self,
        generation: u64,
        channels: usize,
        l: Box<StaticModel>,
        r: Option<Box<StaticModel>>,
    ) {
        self.producer.push_slimmable(generation, channels, l, r);
    }

    /// Pushes a cab-sim pair with current requested_cabsim_generation; `None` clears/bypasses the cab-sim.
    pub fn push_cabsim(&mut self, pair: Option<Box<CabSimPair>>) {
        self.producer.push_cabsim(pair);
    }

    /// Pushes a cab-sim pair with explicit generation timestamp.
    pub fn push_cabsim_with_gen(&mut self, generation: u64, pair: Option<Box<CabSimPair>>) {
        self.producer.push_cabsim_with_gen(generation, pair);
    }

    /// Pushes an oversampling engine pair stamped with current requested OS generation.
    pub fn push_os_pair(&mut self, l: OversampleEngine, r: OversampleEngine) {
        self.producer.push_os_pair(l, r);
    }

    /// Pushes an oversampling engine pair with explicit generation timestamp.
    pub fn push_os_with_gen(&mut self, generation: u64, l: OversampleEngine, r: OversampleEngine) {
        self.producer.push_os_with_gen(generation, l, r);
    }

    /// Requests a resampler renegotiation and delivers the rebuilt resampler.
    pub fn request_resampler_swap(&mut self, host_rate: u32, nam_rate: u32) -> anyhow::Result<()> {
        self.producer.request_resampler_swap(host_rate, nam_rate)
    }

    /// Publishes a detected host rate so `sync_rate` requests a rebuild.
    pub fn publish_host_rate(&mut self, rate: u32) {
        self.producer.publish_host_rate(rate);
    }

    /// Changes the model's active NAM rate (drives `current_nam_rate`).
    pub fn set_nam_rate(&mut self, rate: u32) {
        self.rt.set_nam_rate(rate);
    }

    // ── RT face ─────────────────────────────────────────────────────────────

    /// Executes one audio quantum (see `SwapRtSide::run_callback`).
    pub fn run_callback(&mut self, in_l: &mut [f32], in_r: &mut [f32], n: usize) -> usize {
        self.rt.run_callback(in_l, in_r, n)
    }

    /// Drains and drops the GC channel (main-thread side). Returns the number
    /// of retired items — a progress signal that swaps actually cascade.
    pub fn consume_gc(&mut self) -> usize {
        self.rt.consume_gc()
    }

    // ── Accessors (RT state inspection for tests) ───────────────────────────

    /// Processed left output buffer from the latest callback.
    pub fn out_l(&self) -> &[f32] {
        self.rt.out_l()
    }

    /// Processed right output buffer from the latest callback.
    pub fn out_r(&self) -> &[f32] {
        self.rt.out_r()
    }

    /// Frame count produced by the latest callback.
    pub fn current_n_pw(&self) -> usize {
        self.rt.current_n_pw()
    }

    /// Active left-channel neural model, if loaded.
    pub fn active_model_l(&self) -> Option<&StaticModel> {
        self.rt.active_model_l()
    }

    /// Active right-channel neural model, if loaded.
    pub fn active_model_r(&self) -> Option<&StaticModel> {
        self.rt.active_model_r()
    }

    /// Active stereo WAV IR cabinet simulator, if loaded.
    pub fn active_cabsim(&self) -> Option<&CabSimPair> {
        self.rt.active_cabsim()
    }

    /// Attaches a dedicated SPSC channel for neural cabinet slot installation and rebuilds.
    pub fn attach_cab_nam_channel(
        &mut self,
    ) -> rtrb::Producer<crate::standalone::cabinet::PipeCabNamPayload> {
        let (prod, cons) = rtrb::RingBuffer::new(8);
        self.rt.state.cab_nam_consumer = Some(cons);
        prod
    }

    /// Active neural cabinet runtime slot, if loaded.
    pub fn active_cab_nam(&self) -> Option<&crate::standalone::cabinet::CabNamSlot> {
        self.rt.state.active_cab_nam.as_ref()
    }

    /// Updates the lock-free cabinet bypass flag observed by the RT callback.
    pub fn set_cab_bypass(&self, bypassed: bool) {
        self.rt
            .state
            .cab_bypass
            .store(bypassed, std::sync::atomic::Ordering::Release);
    }

    /// Returns the currently applied cabinet algorithmic latency in samples.
    pub fn applied_cab_latency(&self) -> u32 {
        self.rt
            .stream_status
            .applied_cabsim_latency
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Increments and returns the requested cabinet generation counter for rate/slot rebuild tests.
    pub fn bump_cab_nam_generation(&self) -> u64 {
        self.rt
            .rt_status
            .requested_cabsim_generation
            .fetch_add(1, std::sync::atomic::Ordering::Release)
            + 1
    }

    /// Whether capture DSP currently runs in mono mode.
    pub fn process_mono(&self) -> bool {
        self.rt.process_mono()
    }

    /// Effective linear input gain multiplier applied before inference.
    pub fn input_gain_mult(&self) -> f32 {
        self.rt.input_gain_mult()
    }

    /// Effective linear output gain multiplier applied after inference.
    pub fn output_gain_mult(&self) -> f32 {
        self.rt.output_gain_mult()
    }

    /// Shared real-time telemetry and status flags observed by this harness.
    pub fn rt_status(&self) -> &RtStatusFlags {
        self.rt.rt_status()
    }

    /// Total frames processed across callbacks since initialization.
    pub fn frame_count(&self) -> u32 {
        self.rt.frame_count()
    }

    /// Current host sample rate in Hz configured on this harness.
    pub fn current_host_rate(&self) -> u32 {
        self.rt.current_host_rate()
    }

    /// Executes the canonical real-time prologue directly, returning the outcome.
    pub fn run_prologue(&mut self) -> PrologueOutcome {
        self.rt.run_prologue()
    }

    /// Number of retired items currently parked or waiting on the SPSC GC ring.
    pub fn gc_pending(&self) -> usize {
        self.rt.gc_pending()
    }

    /// Number of retired items still queued for off-RT disposal, including
    /// both the SPSC GC channel and the 16-slot parking lot.
    pub fn gc_in_flight(&self) -> usize {
        self.rt.gc_in_flight()
    }

    /// `true` while any structural/scalar command is still queued or parked —
    /// the RT callback has not yet finished absorbing the current burst.
    pub fn commands_pending(&self) -> bool {
        self.rt.commands_pending()
    }

    /// Maximum working-buffer length for input slices (the pipeline clamps to
    /// `MAX_RESAMP_BUF` anyway).
    pub const MAX_BUF: usize = MAX_RESAMP_BUF;

    /// Oversampled working-buffer length.
    pub const MAX_OS_BUF: usize = MAX_OS_BUF;

    /// The shared RT status flags (main-thread read face for gates).
    pub fn rt_status_arc(&self) -> Arc<RtStatusFlags> {
        self.rt.rt_status_arc()
    }

    /// The stream status flags (latency snapshot).
    pub fn stream_status(&self) -> &Arc<crate::standalone::pw_host::StreamStatusFlags> {
        self.rt.stream_status()
    }

    /// Returns a playback-side reader for the harness's internal `DspBridge`.
    pub fn bridge_reader(&self) -> DspBridgeReader {
        self.rt.bridge_reader()
    }

    /// Returns a capture-side writer for the harness's internal `DspBridge`.
    ///
    /// Benchmarks isolating the bridge publish/delivery stages must stay
    /// single-threaded and must not invoke [`Self::run_callback`] while the
    /// returned writer is alive (single-producer SPSC contract).
    pub fn bridge_writer(&self) -> DspBridgeWriter {
        self.rt.bridge_writer()
    }

    /// Configures the active gate topology (`Silence` vs `Musical`).
    pub fn configure_gate_mode(&mut self, gate_mode: crate::standalone::cli::GateMode) {
        self.rt.configure_gate_mode(gate_mode);
    }

    /// Returns the active gate topology.
    pub fn gate_mode(&self) -> crate::standalone::cli::GateMode {
        self.rt.gate_mode()
    }

    /// Returns `true` when the musical gate is actively attenuating audio (`> 0.5 dB` GR).
    pub fn musical_gate_attenuating(&self) -> bool {
        self.rt.musical_gate_attenuating()
    }

    /// Whether the production DC blocker is enabled on the RT face.
    pub fn dc_blocker_enabled(&self) -> bool {
        self.rt.state.dc_blocker.is_enabled()
    }
}
