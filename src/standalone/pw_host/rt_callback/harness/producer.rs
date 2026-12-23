// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use neural_amp_modeler_rs::common::spsc::{
    CabSimSwapPayload, ParamPayload, ResamplerSwapPayload, RtStatusFlags, SlimModelPair,
};
use neural_amp_modeler_rs::dsp::cabsim::adapter::CabSimPair;
use neural_amp_modeler_rs::dsp::gate::GateParams;
use neural_amp_modeler_rs::dsp::oversample::{OsEnginePair, OversampleEngine};
use neural_amp_modeler_rs::dsp::pipeline::MAX_RESAMP_BUF;
use neural_amp_modeler_rs::dsp::resampler::NamResampler;
use neural_amp_modeler_rs::dsp::resampling::StreamingResampleBuffer;
use neural_amp_modeler_rs::models::StaticModel;
use rtrb::Producer;

/// Main-thread producer face of the swap harness (production SPSC writers).
///
/// This handle is movable to a separate producer thread with **no global
/// mutex** — it mirrors the production single-writer main thread, pushing
/// commands through the same bounded ring buffers the real `process()`
/// callback drains. Every push is counted (`attempted`/`enqueued`/`dropped`)
/// so the throughput harness can prove full swap accounting.
pub struct SwapProducer {
    pub(super) param_producer: Producer<ParamPayload>,
    pub(super) resampler_producer: Producer<Box<ResamplerSwapPayload>>,
    pub(super) cabsim_producer: Producer<Box<CabSimSwapPayload>>,
    pub(super) slimmable_producer: Producer<Box<SlimModelPair>>,
    pub(super) os_producer: Producer<Box<OsEnginePair>>,
    pub(super) shared_target_rate: Arc<AtomicU32>,
    pub(super) rt_status: Arc<RtStatusFlags>,
    /// Total push attempts (every `push_*` call).
    pub(super) attempted: AtomicU64,
    /// Successful pushes (command entered the SPSC ring).
    pub(super) enqueued: AtomicU64,
    /// Rejected pushes (ring full — the bounded channel dropped the command).
    pub(super) dropped: AtomicU64,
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
