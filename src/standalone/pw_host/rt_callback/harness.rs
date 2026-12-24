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
//! 5. the `RESAMP_SWAP_PENDING` fail-closed rollback guard,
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

mod producer;
mod rt_side;

pub use producer::SwapProducer;
pub use rt_side::SwapRtSide;

use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};

use crate::standalone::cli::GateConfig;
use crate::standalone::pw_host::capture::state::{CaptureState, RtHostChannels};
use crate::standalone::pw_host::rt_callback::{
    PrologueOutcome, RtDspParts, assemble_rt_dsp, cabsim_swap_drain, os_swap_drain, pipeline,
    resampler_swap_drain, slimmable_swap_drain,
};
use neural_amp_modeler_rs::common::diagnostics::SystemSnapshot;
use neural_amp_modeler_rs::common::spsc::{RtStatusFlags, setup_spsc};
use neural_amp_modeler_rs::dsp::cabsim::adapter::CabSimPair;
use neural_amp_modeler_rs::dsp::gate::GateParams;
use neural_amp_modeler_rs::dsp::oversample::{OversampleEngine, OversampleFactor};
use neural_amp_modeler_rs::dsp::pipeline::{
    DspBridge, DspBridgeReader, DspBridgeWriter, MAX_RESAMP_BUF,
};
use neural_amp_modeler_rs::dsp::resampler::NamResampler;
use neural_amp_modeler_rs::dsp::resampling::StreamingResampleBuffer;
use neural_amp_modeler_rs::models::StaticModel;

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
