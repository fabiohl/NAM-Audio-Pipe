// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use neural_amp_modeler_rs::common::spsc::{GcItem, RtStatusFlags, RtSwapDrain};
use neural_amp_modeler_rs::dsp::cabsim::adapter::CabSimPair;
use neural_amp_modeler_rs::dsp::pipeline::{
    BridgeRef, DspBridge, DspBridgeReader, DspBridgeWriter, MAX_RESAMP_BUF,
};
use neural_amp_modeler_rs::models::StaticModel;
use rtrb::Consumer;

use crate::standalone::pw_host::capture::state::{CaptureState, RtHostChannels};
use crate::standalone::pw_host::rt_callback::{PrologueOutcome, rt_quantum_prologue};

use super::{CallbackAccounting, MAX_OS_BUF};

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
    pub(super) current_host_rate: u32,
    /// `n_pw` of the most recent `run_callback` (valid output frames).
    pub(super) last_n_pw: usize,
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
    pub(super) fn configure_production_stages(&mut self, host_rate: u32) {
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
    /// capture callback builds (see `capture/setup.rs`).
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
            0,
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
