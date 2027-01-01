// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Authoritative Criterion suite for the `NAM-Audio-Pipe`-owned RT hot paths.
//!
//! Three clean groups cover what the DSP engine benchmarks cannot see:
//!
//! - [`PIPE_Stage`] — the Pipe-owned micro-stages: SPA capture validation,
//!   `DspBridge` playback delivery, recording pool enqueue (audio and silence),
//!   saturated command-SPSC drain and the isolated `rt_log_ring` producer.
//! - [`PIPE_Overhead`] — `RtSwapHarness` orchestration: passthrough at the
//!   micro quantum (64) and the production PipeWire quantum (256), WAV IR and
//!   neural `CabNamSlot` bypass crossfades, and the `EcoSilence` closed-gate
//!   CPU-skip path.
//! - [`PIPE_FullCycle`] — end-to-end anchors mirroring `rt_deadline_full`:
//!   SPA capture → real A1/A2 + CabSim DSP → recording enqueue → playback
//!   delivery, at 64 and 256 frames.
//!
//! Every measured section performs only production work: no assertions,
//! logging, allocation, or pool recycling inside the timed region. Input
//! buffers are refilled and the recording pool is recycled outside the timer;
//! preflight/post-bench invariants (finite samples, non-silent effect, stereo
//! disambiguation `out_l != out_r`, zero recording overruns) are checked
//! strictly before or after the measured loop.
//!
//! This suite is a relative regression detector. Absolute deadline/jitter
//! certification remains in `tests/rt_metrics.rs` (`pipe_long_receipt`).
//!
//! Requires `--features testing` (the harness and micro-stage helpers are
//! test-only).

#![cfg(feature = "testing")]

use std::hint::black_box;
use std::time::{Duration, Instant};

use criterion::{Criterion, Throughput, criterion_group, criterion_main};

use nam_audio_pipe::recording::{
    OVERRUN_COUNT, RecordingReceiver, RecordingSender, create_recording_transport,
};
use nam_audio_pipe::standalone::cabinet::{CabAssetKind, PipeCabNamPayload, build_cab_nam_slot};
use nam_audio_pipe::standalone::cli::{GateConfig, GateMode};
use nam_audio_pipe::standalone::pw_host::output_pw::deliver_playback_pair_fail_closed;
use nam_audio_pipe::standalone::pw_host::{
    MAX_PARAM_BUDGET, RtSwapHarness, TestingLogRingProbe, handle_spa_pair_fail_closed,
    resolve_capture_chunk_window, send_recording_audio, send_recording_silence,
};
use neural_amp_modeler_rs::SystemSnapshot;
use neural_amp_modeler_rs::common::spsc::{
    RT_STATUS_HOST_CONTRACT_VIOLATION, RT_STATUS_IS_SILENT, RtStatusFlags,
};
use neural_amp_modeler_rs::dsp::cabsim::adapter::{CabSimAdapter, CabSimPair};
use neural_amp_modeler_rs::dsp::cabsim::conv::ConvEngine;
use neural_amp_modeler_rs::loader::dispatcher::build_model;
use neural_amp_modeler_rs::loader::nam_json::parse_nam_json;
use neural_amp_modeler_rs::models::{NamModel, StaticModel};
use pipewire::spa::sys::{SPA_LOG_LEVEL_INFO, spa_chunk};

const SAMPLE_RATE: u32 = 48_000;
const BLOCK: usize = 64;
const FULL_BLOCK: usize = 256;
const MICRO_BATCH: usize = 64;
const PARTITION: usize = 512;
const IR_LEN: usize = 4096;
const SIGNAL_HZ: f32 = 440.0;
const RIGHT_GAIN: f32 = -0.7;
const LOG_MSG: &str = "rt_gate representative pipewire log event";

const WAVENET_A1_JSON: &str = include_str!("../tests/fixtures/models/wavenet_a1_standard.nam");
const WAVENET_A2_JSON: &str = include_str!("../tests/fixtures/models/a2_example.nam");
const LINEAR_CAB_JSON: &str = r#"{
    "version":"0.6.0",
    "architecture":"Linear",
    "sample_rate":48000,
    "config":{"receptive_field":2,"bias":false},
    "weights":[0.5, 0.0]
}"#;

fn model(json: &str) -> Box<StaticModel> {
    let data = parse_nam_json(json).expect("parse fixture");
    let mut model = build_model(&data).expect("build model");
    model.prewarm(64);
    model
}

fn cabsim_pair() -> Box<CabSimPair> {
    fn synth_ir(len: usize, freq: f32, decay: f32) -> Vec<f32> {
        let sr = SAMPLE_RATE as f32;
        (0..len)
            .map(|i| {
                let t = i as f32 / sr;
                (std::f32::consts::TAU * freq * t).sin() * (-decay * t).exp()
            })
            .collect()
    }
    let mk = |ir: &[f32]| {
        CabSimAdapter::new(Box::new(ConvEngine::new(ir, PARTITION).expect("conv")))
            .expect("adapter")
    };
    let ir_l = synth_ir(IR_LEN, 880.0, 14.0);
    let ir_r = synth_ir(IR_LEN, 1760.0, 22.0);
    Box::new(CabSimPair::new(
        Box::new(mk(&ir_l)),
        Box::new(mk(&ir_r)),
        SAMPLE_RATE,
        ir_l == ir_r,
    ))
}

/// Deterministic AC excitation: a 440 Hz sine on L and `-0.7 * L` on R, so the
/// two channels never collapse and every stereo scenario can be disambiguated.
struct Signal {
    l: Vec<f32>,
    r: Vec<f32>,
    block: usize,
}

impl Signal {
    fn new(blocks: usize, block: usize) -> Self {
        let total = blocks * block;
        let mut l = Vec::with_capacity(total);
        let mut r = Vec::with_capacity(total);
        for i in 0..total {
            let phase = std::f32::consts::TAU * SIGNAL_HZ * (i as f32 / SAMPLE_RATE as f32);
            let left = phase.sin();
            l.push(left);
            r.push(RIGHT_GAIN * left);
        }
        Self { l, r, block }
    }

    fn block(&self, index: usize) -> (&[f32], &[f32]) {
        let start = index * self.block;
        (
            &self.l[start..start + self.block],
            &self.r[start..start + self.block],
        )
    }
}

/// One batch of per-callback input buffers. Refilling happens outside the
/// timed region because `run_callback` processes its input in place.
struct BatchBuffers {
    signal: Signal,
    l: Vec<Vec<f32>>,
    r: Vec<Vec<f32>>,
}

impl BatchBuffers {
    fn new(block: usize) -> Self {
        let signal = Signal::new(MICRO_BATCH, block);
        let mut buffers = Self {
            signal,
            l: (0..MICRO_BATCH).map(|_| vec![0.0; block]).collect(),
            r: (0..MICRO_BATCH).map(|_| vec![0.0; block]).collect(),
        };
        buffers.refill();
        buffers
    }

    fn refill(&mut self) {
        for (index, (dst_l, dst_r)) in self.l.iter_mut().zip(self.r.iter_mut()).enumerate() {
            let (src_l, src_r) = self.signal.block(index);
            dst_l.copy_from_slice(src_l);
            dst_r.copy_from_slice(src_r);
        }
    }

    fn zero(&mut self) {
        for (l, r) in self.l.iter_mut().zip(self.r.iter_mut()) {
            l.fill(0.0);
            r.fill(0.0);
        }
    }

    fn pair(&mut self, index: usize) -> (&mut [f32], &mut [f32]) {
        (self.l[index].as_mut_slice(), self.r[index].as_mut_slice())
    }
}

fn assert_finite(scenario: &str, l: &[f32], r: &[f32]) {
    assert!(
        l.iter().all(|s| s.is_finite()) && r.iter().all(|s| s.is_finite()),
        "scenario {scenario}: output contains non-finite samples"
    );
}

fn assert_effect_energy(scenario: &str, l: &[f32], r: &[f32]) {
    let energy_l: f32 = l.iter().map(|s| s * s).sum();
    let energy_r: f32 = r.iter().map(|s| s * s).sum();
    assert!(
        energy_l > 1e-9 && energy_r > 1e-9,
        "scenario {scenario}: expected non-silent output (energy_l={energy_l}, energy_r={energy_r})"
    );
}

fn assert_stereo_distinct(scenario: &str, l: &[f32], r: &[f32]) {
    assert!(
        l.iter().zip(r).any(|(left, right)| left != right),
        "scenario {scenario}: dual-mono output collapsed (out_l == out_r)"
    );
}

fn recycle_recording(receiver: &mut RecordingReceiver) -> usize {
    let mut recycled = 0;
    while let Some(in_flight) = receiver.pool_consumer_mut().try_pop() {
        let _ = in_flight.release();
        recycled += 1;
    }
    recycled
}

fn overruns() -> u64 {
    OVERRUN_COUNT.load(std::sync::atomic::Ordering::Relaxed)
}

fn push_block_throughput(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
) {
    group.throughput(Throughput::Elements((BLOCK * MICRO_BATCH) as u64));
}

/// Builds and warms a harness with optional L/R models and CabSim.
fn harness(
    model_l: Option<Box<StaticModel>>,
    model_r: Option<Box<StaticModel>>,
    cabsim: bool,
) -> RtSwapHarness {
    let mut h = RtSwapHarness::new(SAMPLE_RATE, SAMPLE_RATE).expect("rt harness");
    h.push_load_model(model_l, model_r, 1.0, 1.0, SAMPLE_RATE);
    if cabsim {
        h.push_cabsim(Some(cabsim_pair()));
    }
    h.push_input_gain(1.0);
    h.push_output_gain(1.0);
    let signal = Signal::new(16, BLOCK);
    for index in 0..16 {
        let (src_l, src_r) = signal.block(index);
        let mut l = [0.0f32; BLOCK];
        let mut r = [0.0f32; BLOCK];
        l.copy_from_slice(src_l);
        r.copy_from_slice(src_r);
        h.run_callback(&mut l, &mut r, BLOCK);
    }
    h.consume_gc();
    h
}

// ── Group 1: Pipe-owned micro-stages ────────────────────────────────────────

fn bench_spa_capture(c: &mut Criterion) {
    let mut group = c.benchmark_group("PIPE_Stage");
    push_block_throughput(&mut group);

    let signal = Signal::new(1, BLOCK);
    let mut l = [0.0f32; BLOCK];
    let mut r = [0.0f32; BLOCK];
    l.copy_from_slice(signal.block(0).0);
    r.copy_from_slice(signal.block(0).1);

    let n_bytes = BLOCK * std::mem::size_of::<f32>();
    let chunk = spa_chunk {
        offset: 0,
        size: n_bytes as u32,
        stride: std::mem::size_of::<f32>() as i32,
        flags: 0,
    };
    let chunk_l = chunk;
    let chunk_r = chunk;
    let chunk_l_ptr = &raw const chunk_l;
    let chunk_r_ptr = &raw const chunk_r;
    let ptr_l = l.as_ptr() as usize;
    let ptr_r = r.as_ptr() as usize;
    let rt_status = RtStatusFlags::default();

    // SAFETY: local live aligned buffers and initialized `spa_chunk` descriptors.
    let win_l = unsafe {
        resolve_capture_chunk_window(chunk_l_ptr, ptr_l, n_bytes, ptr_r, n_bytes, &rt_status)
    };
    // SAFETY: same local live aligned buffers and initialized `spa_chunk` descriptors.
    let win_r = unsafe {
        resolve_capture_chunk_window(chunk_r_ptr, ptr_l, n_bytes, ptr_r, n_bytes, &rt_status)
    };
    assert!(
        matches!((win_l, win_r), (Some(_), Some(_))),
        "SPA_Capture_Validate_64: valid descriptors must resolve"
    );
    assert!(
        !rt_status.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION),
        "SPA_Capture_Validate_64: preflight raised a contract violation"
    );

    group.bench_function("SPA_Capture_Validate_64", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let start = Instant::now();
                for _ in 0..MICRO_BATCH {
                    // SAFETY: local live aligned buffers and initialized `spa_chunk` descriptors.
                    let win_l = unsafe {
                        resolve_capture_chunk_window(
                            chunk_l_ptr,
                            ptr_l,
                            n_bytes,
                            ptr_r,
                            n_bytes,
                            &rt_status,
                        )
                    };
                    // SAFETY: same local live aligned buffers and initialized `spa_chunk` descriptors.
                    let win_r = unsafe {
                        resolve_capture_chunk_window(
                            chunk_r_ptr,
                            ptr_l,
                            n_bytes,
                            ptr_r,
                            n_bytes,
                            &rt_status,
                        )
                    };
                    let pair = if let (Some((offset_l, size_l)), Some((offset_r, size_r))) =
                        (win_l, win_r)
                    {
                        // SAFETY: same local live aligned buffers and initialized `spa_chunk` descriptors.
                        unsafe {
                            handle_spa_pair_fail_closed(
                                ptr_l,
                                n_bytes,
                                chunk_l_ptr,
                                offset_l,
                                size_l,
                                ptr_r,
                                n_bytes,
                                chunk_r_ptr,
                                offset_r,
                                size_r,
                                &rt_status,
                            )
                        }
                    } else {
                        None
                    };
                    black_box(pair);
                }
                total += start.elapsed();
                assert!(
                    !rt_status.check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION),
                    "SPA_Capture_Validate_64: measured batch raised a contract violation"
                );
            }
            total
        });
    });
    group.finish();
}

fn bench_bridge_delivery(c: &mut Criterion) {
    let mut group = c.benchmark_group("PIPE_Stage");
    push_block_throughput(&mut group);

    let h = RtSwapHarness::new(SAMPLE_RATE, SAMPLE_RATE).expect("rt harness");
    let reader = h.bridge_reader();
    let writer = h.bridge_writer();
    let signal = Signal::new(MICRO_BATCH, BLOCK);
    let mut last_bridge_gen = 0u64;

    let n_bytes = BLOCK * std::mem::size_of::<f32>();
    let chunk = spa_chunk {
        offset: 0,
        size: n_bytes as u32,
        stride: std::mem::size_of::<f32>() as i32,
        flags: 0,
    };
    let mut chunk_l = chunk;
    let mut chunk_r = chunk;
    let mut pb_l = [0.0f32; BLOCK];
    let mut pb_r = [0.0f32; BLOCK];
    let pb_ptr_l = pb_l.as_mut_ptr() as usize;
    let pb_ptr_r = pb_r.as_mut_ptr() as usize;
    let pb_chunk_l_ptr = &raw mut chunk_l;
    let pb_chunk_r_ptr = &raw mut chunk_r;
    let rt_status = RtStatusFlags::default();

    let (pre_l, pre_r) = signal.block(0);
    writer.write_block(pre_l, pre_r, BLOCK, false);
    // SAFETY: the playback descriptors and buffers are the live preallocated
    // resources of this benchmark; the fail-closed helper validates the pair
    // before forming any slice.
    let delivered = unsafe {
        reader.read_block(&mut last_bridge_gen, |src_l, src_r| {
            deliver_playback_pair_fail_closed(
                pb_ptr_l,
                n_bytes,
                pb_chunk_l_ptr,
                pb_ptr_r,
                n_bytes,
                pb_chunk_r_ptr,
                src_l.as_ptr(),
                src_r.as_ptr(),
                std::mem::size_of_val(src_l),
                &rt_status,
            )
        })
    }
    .flatten();
    assert_eq!(
        delivered,
        Some(BLOCK),
        "Bridge_Playback_Deliver_64: preflight delivery failed"
    );
    assert_finite("Bridge_Playback_Deliver_64", &pb_l, &pb_r);
    assert_stereo_distinct("Bridge_Playback_Deliver_64", &pb_l, &pb_r);

    group.bench_function("Bridge_Playback_Deliver_64", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let start = Instant::now();
                for index in 0..MICRO_BATCH {
                    let (src_l, src_r) = signal.block(index);
                    writer.write_block(src_l, src_r, BLOCK, false);
                    // SAFETY: same live descriptors/buffers as the preflight;
                    // the pair is validated before any slice is formed.
                    let delivered = unsafe {
                        reader.read_block(&mut last_bridge_gen, |bridge_l, bridge_r| {
                            deliver_playback_pair_fail_closed(
                                pb_ptr_l,
                                n_bytes,
                                pb_chunk_l_ptr,
                                pb_ptr_r,
                                n_bytes,
                                pb_chunk_r_ptr,
                                bridge_l.as_ptr(),
                                bridge_r.as_ptr(),
                                std::mem::size_of_val(bridge_l),
                                &rt_status,
                            )
                        })
                    };
                    black_box(delivered);
                }
                total += start.elapsed();
                assert_finite("Bridge_Playback_Deliver_64", &pb_l, &pb_r);
                assert_stereo_distinct("Bridge_Playback_Deliver_64", &pb_l, &pb_r);
            }
            total
        });
    });
    group.finish();
}

fn bench_recording_audio(c: &mut Criterion) {
    let mut group = c.benchmark_group("PIPE_Stage");
    push_block_throughput(&mut group);

    let (mut sender, mut receiver) = create_recording_transport();
    let signal = Signal::new(1, BLOCK);
    let (src_l, src_r) = signal.block(0);

    let baseline_overruns = overruns();
    send_recording_audio(&mut sender, BLOCK, src_l, src_r, None);
    let recycled = recycle_recording(&mut receiver);
    assert_eq!(
        recycled, 1,
        "preflight must publish exactly one recording block"
    );
    assert_eq!(
        overruns(),
        baseline_overruns,
        "Recording_Enqueue_Audio_64: preflight overran the pool"
    );

    group.bench_function("Recording_Enqueue_Audio_64", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let start = Instant::now();
                for _ in 0..MICRO_BATCH {
                    send_recording_audio(&mut sender, BLOCK, src_l, src_r, None);
                }
                total += start.elapsed();
                let recycled = recycle_recording(&mut receiver);
                assert_eq!(
                    recycled, MICRO_BATCH,
                    "Recording_Enqueue_Audio_64: every batch block must reach the pool"
                );
                assert_eq!(
                    overruns(),
                    baseline_overruns,
                    "Recording_Enqueue_Audio_64: pool overrun inside a measured batch"
                );
            }
            total
        });
    });
    group.finish();
}

fn bench_recording_silence(c: &mut Criterion) {
    let mut group = c.benchmark_group("PIPE_Stage");
    push_block_throughput(&mut group);

    let (mut sender, mut receiver) = create_recording_transport();
    let baseline_overruns = overruns();

    group.bench_function("Recording_Enqueue_Silence_64", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let start = Instant::now();
                for _ in 0..MICRO_BATCH {
                    send_recording_silence(&mut sender, BLOCK, None);
                }
                total += start.elapsed();
                recycle_recording(&mut receiver);
                assert_eq!(
                    overruns(),
                    baseline_overruns,
                    "Recording_Enqueue_Silence_64: silence accounting raised an overrun"
                );
            }
            total
        });
    });
    group.finish();
}

fn bench_spsc_saturated(c: &mut Criterion) {
    let mut group = c.benchmark_group("PIPE_Stage");
    group.throughput(Throughput::Elements(
        (MICRO_BATCH * MAX_PARAM_BUDGET) as u64,
    ));

    let mut h = RtSwapHarness::new(SAMPLE_RATE, SAMPLE_RATE).expect("rt harness");
    for _ in 0..neural_amp_modeler_rs::common::spsc::SPSC_CAPACITY {
        h.push_input_gain(1.0);
    }
    let preflight = h.run_prologue();
    assert_eq!(
        preflight.param_pops(),
        MAX_PARAM_BUDGET,
        "SPSC_Drain_Saturated: preflight did not drain a full parameter budget"
    );
    h.consume_gc();

    group.bench_function("SPSC_Drain_Saturated", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                for _ in 0..MICRO_BATCH {
                    for _ in 0..MAX_PARAM_BUDGET {
                        h.push_input_gain(1.0);
                    }
                    let start = Instant::now();
                    let outcome = h.run_prologue();
                    total += start.elapsed();
                    let retired = h.consume_gc();
                    assert_eq!(
                        outcome.param_pops(),
                        MAX_PARAM_BUDGET,
                        "SPSC_Drain_Saturated: saturated queue drained fewer commands than the budget"
                    );
                    black_box(retired);
                }
            }
            total
        });
    });
    group.finish();
}

fn bench_rt_log_ring(c: &mut Criterion) {
    let mut group = c.benchmark_group("PIPE_Stage");
    push_block_throughput(&mut group);

    let mut probe = TestingLogRingProbe::new();
    assert!(
        probe.push(SPA_LOG_LEVEL_INFO, 0, "rt_gate.rs", LOG_MSG),
        "RtLogRing_Push_64: preflight push rejected"
    );
    assert_eq!(
        probe.drain(),
        1,
        "RtLogRing_Push_64: preflight drain mismatch"
    );

    group.bench_function("RtLogRing_Push_64", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let start = Instant::now();
                for _ in 0..MICRO_BATCH {
                    let pushed = probe.push(SPA_LOG_LEVEL_INFO, 0, "rt_gate.rs", LOG_MSG);
                    black_box(pushed);
                }
                total += start.elapsed();
                assert_eq!(
                    probe.drain(),
                    MICRO_BATCH,
                    "RtLogRing_Push_64: measured batch lost a record"
                );
            }
            total
        });
    });
    group.finish();
}

// ── Group 2: RtSwapHarness orchestration and Pipe-only resources ────────────

fn bench_passthrough(c: &mut Criterion) {
    let mut group = c.benchmark_group("PIPE_Overhead");

    for (id, block) in [("Passthrough_64", BLOCK), ("Passthrough_256", FULL_BLOCK)] {
        group.throughput(Throughput::Elements((block * MICRO_BATCH) as u64));
        let mut h = harness(None, None, false);
        let mut buffers = BatchBuffers::new(block);

        let (pre_l, pre_r) = buffers.pair(0);
        let n_pw = h.run_callback(pre_l, pre_r, block);
        assert_eq!(
            n_pw, block,
            "scenario {id}: preflight processed {n_pw}/{block}"
        );
        assert_finite(id, h.out_l(), h.out_r());
        assert_stereo_distinct(id, h.out_l(), h.out_r());

        group.bench_function(id, |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    buffers.refill();
                    let start = Instant::now();
                    for index in 0..MICRO_BATCH {
                        let (l, r) = buffers.pair(index);
                        let n = h.run_callback(l, r, block);
                        black_box(n);
                    }
                    total += start.elapsed();
                    assert_finite(id, h.out_l(), h.out_r());
                    assert_stereo_distinct(id, h.out_l(), h.out_r());
                }
                total
            });
        });
    }
    group.finish();
}

fn bench_cab_bypass_wav(c: &mut Criterion) {
    let mut group = c.benchmark_group("PIPE_Overhead");
    push_block_throughput(&mut group);

    let mut h = RtSwapHarness::new_with_gate_config(SAMPLE_RATE, SAMPLE_RATE, GateConfig::Off)
        .expect("rt harness");
    h.push_input_gain(1.0);
    h.push_output_gain(1.0);
    h.push_cabsim(Some(cabsim_pair()));
    let mut buffers = BatchBuffers::new(BLOCK);
    let (l, r) = buffers.pair(0);
    h.run_callback(l, r, BLOCK);
    assert!(
        h.active_cabsim().is_some(),
        "CabBypass_Crossfade_WAV_64: WAV cabinet did not install"
    );
    for index in 0..MICRO_BATCH {
        buffers.refill();
        h.set_cab_bypass(index % 2 == 1);
        let (l, r) = buffers.pair(0);
        h.run_callback(l, r, BLOCK);
    }

    buffers.refill();
    h.set_cab_bypass(true);
    let (pre_l, pre_r) = buffers.pair(0);
    h.run_callback(pre_l, pre_r, BLOCK);
    assert_finite("CabBypass_Crossfade_WAV_64", h.out_l(), h.out_r());
    assert_effect_energy("CabBypass_Crossfade_WAV_64", h.out_l(), h.out_r());
    assert_stereo_distinct("CabBypass_Crossfade_WAV_64", h.out_l(), h.out_r());

    group.bench_function("CabBypass_Crossfade_WAV_64", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                buffers.refill();
                let start = Instant::now();
                for index in 0..MICRO_BATCH {
                    h.set_cab_bypass(index % 2 == 1);
                    let (l, r) = buffers.pair(index);
                    let n = h.run_callback(l, r, BLOCK);
                    black_box(n);
                }
                total += start.elapsed();
                assert_finite("CabBypass_Crossfade_WAV_64", h.out_l(), h.out_r());
                assert_effect_energy("CabBypass_Crossfade_WAV_64", h.out_l(), h.out_r());
                assert_stereo_distinct("CabBypass_Crossfade_WAV_64", h.out_l(), h.out_r());
            }
            total
        });
    });
    group.finish();
}

fn bench_cab_bypass_nam(c: &mut Criterion) {
    let mut group = c.benchmark_group("PIPE_Overhead");
    push_block_throughput(&mut group);

    let sys = SystemSnapshot::capture();
    let mut h = RtSwapHarness::new_with_gate_config(SAMPLE_RATE, SAMPLE_RATE, GateConfig::Off)
        .expect("rt harness");
    h.push_input_gain(1.0);
    h.push_output_gain(1.0);
    let mut cab_producer = h.attach_cab_nam_channel();
    let slot = build_cab_nam_slot(
        LINEAR_CAB_JSON.as_bytes(),
        CabAssetKind::NamModel,
        "rt_gate_cab.nam",
        SAMPLE_RATE,
        &sys,
    )
    .expect("build neural cabinet slot");
    let generation = h.bump_cab_nam_generation();
    cab_producer
        .push(PipeCabNamPayload::from_slot(generation, slot))
        .expect("install neural cabinet slot");

    let mut buffers = BatchBuffers::new(BLOCK);
    let (l, r) = buffers.pair(0);
    h.run_callback(l, r, BLOCK);
    assert!(
        h.active_cab_nam().is_some(),
        "CabBypass_Crossfade_NAM_64: neural cabinet did not install"
    );
    for index in 0..MICRO_BATCH {
        buffers.refill();
        h.set_cab_bypass(index % 2 == 1);
        let (l, r) = buffers.pair(0);
        h.run_callback(l, r, BLOCK);
    }

    buffers.refill();
    h.set_cab_bypass(true);
    let (pre_l, pre_r) = buffers.pair(0);
    h.run_callback(pre_l, pre_r, BLOCK);
    assert_finite("CabBypass_Crossfade_NAM_64", h.out_l(), h.out_r());
    assert_effect_energy("CabBypass_Crossfade_NAM_64", h.out_l(), h.out_r());
    assert_stereo_distinct("CabBypass_Crossfade_NAM_64", h.out_l(), h.out_r());

    group.bench_function("CabBypass_Crossfade_NAM_64", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                buffers.refill();
                let start = Instant::now();
                for index in 0..MICRO_BATCH {
                    h.set_cab_bypass(index % 2 == 1);
                    let (l, r) = buffers.pair(index);
                    let n = h.run_callback(l, r, BLOCK);
                    black_box(n);
                }
                total += start.elapsed();
                assert_finite("CabBypass_Crossfade_NAM_64", h.out_l(), h.out_r());
                assert_effect_energy("CabBypass_Crossfade_NAM_64", h.out_l(), h.out_r());
                assert_stereo_distinct("CabBypass_Crossfade_NAM_64", h.out_l(), h.out_r());
            }
            total
        });
    });
    group.finish();
}

fn bench_gate_eco_silence_closed(c: &mut Criterion) {
    let mut group = c.benchmark_group("PIPE_Overhead");
    push_block_throughput(&mut group);

    let mut h = RtSwapHarness::new_with_gate_config_and_mode(
        SAMPLE_RATE,
        SAMPLE_RATE,
        GateConfig::default_on(),
        GateMode::Silence,
    )
    .expect("rt harness");
    h.push_load_model(
        Some(model(WAVENET_A1_JSON)),
        Some(model(WAVENET_A2_JSON)),
        1.0,
        1.0,
        SAMPLE_RATE,
    );
    h.push_input_gain(1.0);
    h.push_output_gain(1.0);

    let mut zeros = BatchBuffers::new(BLOCK);
    zeros.zero();
    let mut closed = false;
    for _ in 0..4096 {
        let (l, r) = zeros.pair(0);
        let n = h.run_callback(l, r, BLOCK);
        if n == 0 && h.rt_status().check_flag(RT_STATUS_IS_SILENT) {
            closed = true;
            break;
        }
    }
    assert!(
        closed,
        "Gate_EcoSilence_Closed_64: gate never reached the EcoSilence closed state"
    );

    group.bench_function("Gate_EcoSilence_Closed_64", |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                let start = Instant::now();
                for index in 0..MICRO_BATCH {
                    let (l, r) = zeros.pair(index);
                    let n = h.run_callback(l, r, BLOCK);
                    black_box(n);
                }
                total += start.elapsed();
                assert!(
                    h.rt_status().check_flag(RT_STATUS_IS_SILENT),
                    "Gate_EcoSilence_Closed_64: gate reopened during the measured batch"
                );
            }
            total
        });
    });
    group.finish();
}

// ── Group 3: Four-stage end-to-end anchors ──────────────────────────────────

struct FullCycle {
    harness: RtSwapHarness,
    reader: neural_amp_modeler_rs::dsp::pipeline::DspBridgeReader,
    sender: RecordingSender,
    receiver: RecordingReceiver,
    last_bridge_gen: u64,
    cap_chunk_l: spa_chunk,
    cap_chunk_r: spa_chunk,
    pb_chunk_l: spa_chunk,
    pb_chunk_r: spa_chunk,
    pb_l: Vec<f32>,
    pb_r: Vec<f32>,
    rt_status: RtStatusFlags,
}

impl FullCycle {
    fn new(block: usize) -> Self {
        let h = harness(
            Some(model(WAVENET_A1_JSON)),
            Some(model(WAVENET_A2_JSON)),
            true,
        );
        let reader = h.bridge_reader();
        let mut last_bridge_gen = 0u64;
        // The warm harness publishes only the first block (the bridge is a
        // single-slot SPSC without a reader during warmup); consume that stale
        // generation so the first measured cycle can publish a fresh one.
        reader.read_block(&mut last_bridge_gen, |left, right| {
            black_box((left.len(), right.len()));
        });
        let (sender, receiver) = create_recording_transport();
        let n_bytes = block * std::mem::size_of::<f32>();
        let chunk = spa_chunk {
            offset: 0,
            size: n_bytes as u32,
            stride: std::mem::size_of::<f32>() as i32,
            flags: 0,
        };
        Self {
            harness: h,
            reader,
            sender,
            receiver,
            last_bridge_gen,
            cap_chunk_l: chunk,
            cap_chunk_r: chunk,
            pb_chunk_l: chunk,
            pb_chunk_r: chunk,
            pb_l: vec![0.0; block],
            pb_r: vec![0.0; block],
            rt_status: RtStatusFlags::default(),
        }
    }

    /// Executes one production cycle: capture validation → DSP → recording
    /// enqueue → playback delivery. No assertions, logging or allocations.
    fn step(&mut self, block: usize, l: &mut [f32], r: &mut [f32]) -> (bool, usize, Option<usize>) {
        let n_bytes = block * std::mem::size_of::<f32>();
        let cap_l_ptr = l.as_ptr() as usize;
        let cap_r_ptr = r.as_ptr() as usize;
        let chunk_l_ptr = &raw const self.cap_chunk_l;
        let chunk_r_ptr = &raw const self.cap_chunk_r;

        // SAFETY: `l`/`r` and `self.cap_chunk_*` are live aligned local/owned buffers.
        let win_l = unsafe {
            resolve_capture_chunk_window(
                chunk_l_ptr,
                cap_l_ptr,
                n_bytes,
                cap_r_ptr,
                n_bytes,
                &self.rt_status,
            )
        };
        // SAFETY: same live aligned local/owned buffers.
        let win_r = unsafe {
            resolve_capture_chunk_window(
                chunk_r_ptr,
                cap_l_ptr,
                n_bytes,
                cap_r_ptr,
                n_bytes,
                &self.rt_status,
            )
        };
        let capture_ok =
            if let (Some((offset_l, size_l)), Some((offset_r, size_r))) = (win_l, win_r) {
                // SAFETY: same live aligned local/owned buffers.
                unsafe {
                    handle_spa_pair_fail_closed(
                        cap_l_ptr,
                        n_bytes,
                        chunk_l_ptr,
                        offset_l,
                        size_l,
                        cap_r_ptr,
                        n_bytes,
                        chunk_r_ptr,
                        offset_r,
                        size_r,
                        &self.rt_status,
                    )
                }
                .is_some()
            } else {
                false
            };

        let n_pw = self.harness.run_callback(l, r, block);
        send_recording_audio(&mut self.sender, n_pw, l, r, None);

        let pb_l_ptr = self.pb_l.as_mut_ptr() as usize;
        let pb_r_ptr = self.pb_r.as_mut_ptr() as usize;
        let pb_chunk_l_ptr = &raw mut self.pb_chunk_l;
        let pb_chunk_r_ptr = &raw mut self.pb_chunk_r;
        let delivered = self
            .reader
            .read_block(&mut self.last_bridge_gen, |src_l, src_r| {
                // SAFETY: playback descriptors and buffers are live preallocated
                // resources; the fail-closed helper validates the pair before
                // forming any slice.
                unsafe {
                    deliver_playback_pair_fail_closed(
                        pb_l_ptr,
                        n_bytes,
                        pb_chunk_l_ptr,
                        pb_r_ptr,
                        n_bytes,
                        pb_chunk_r_ptr,
                        src_l.as_ptr(),
                        src_r.as_ptr(),
                        std::mem::size_of_val(src_l),
                        &self.rt_status,
                    )
                }
            })
            .flatten();

        (capture_ok, n_pw, delivered)
    }
}

fn bench_full_cycle(c: &mut Criterion) {
    let mut group = c.benchmark_group("PIPE_FullCycle");
    group.measurement_time(Duration::from_secs(10));

    for (id, block) in [
        ("RealLoad_4Stage_64", BLOCK),
        ("RealLoad_4Stage_256", FULL_BLOCK),
    ] {
        group.throughput(Throughput::Elements((block * MICRO_BATCH) as u64));
        let mut cycle = FullCycle::new(block);
        let mut buffers = BatchBuffers::new(block);
        let baseline_overruns = overruns();

        {
            let (pre_l, pre_r) = buffers.pair(0);
            let (capture_ok, n_pw, delivered) = cycle.step(block, pre_l, pre_r);
            assert!(
                capture_ok,
                "scenario {id}: preflight capture validation failed"
            );
            assert_eq!(
                n_pw, block,
                "scenario {id}: preflight processed {n_pw}/{block}"
            );
            assert_eq!(
                delivered,
                Some(block),
                "scenario {id}: preflight playback delivery failed"
            );
            assert_finite(id, &cycle.pb_l, &cycle.pb_r);
            assert_effect_energy(id, &cycle.pb_l, &cycle.pb_r);
            assert_stereo_distinct(id, &cycle.pb_l, &cycle.pb_r);
            let recycled = recycle_recording(&mut cycle.receiver);
            assert!(
                recycled > 0,
                "scenario {id}: preflight block did not reach the pool"
            );
            assert_eq!(
                overruns(),
                baseline_overruns,
                "scenario {id}: preflight overran the recording pool"
            );
        }

        group.bench_function(id, |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    buffers.refill();
                    let mut capture_ok = true;
                    let mut full_block = true;
                    let mut delivered_all = true;
                    let start = Instant::now();
                    for index in 0..MICRO_BATCH {
                        let (l, r) = buffers.pair(index);
                        let (ok, n_pw, delivered) = cycle.step(block, l, r);
                        capture_ok &= ok;
                        full_block &= n_pw == block;
                        delivered_all &= delivered == Some(block);
                    }
                    total += start.elapsed();
                    recycle_recording(&mut cycle.receiver);
                    assert!(
                        capture_ok,
                        "scenario {id}: measured capture validation failed"
                    );
                    assert!(
                        full_block,
                        "scenario {id}: measured quantum was not fully processed"
                    );
                    assert!(
                        delivered_all,
                        "scenario {id}: measured playback delivery failed"
                    );
                    assert_finite(id, &cycle.pb_l, &cycle.pb_r);
                    assert_effect_energy(id, &cycle.pb_l, &cycle.pb_r);
                    assert_stereo_distinct(id, &cycle.pb_l, &cycle.pb_r);
                    assert_eq!(
                        overruns(),
                        baseline_overruns,
                        "scenario {id}: measured batch overran the recording pool"
                    );
                }
                total
            });
        });
    }
    group.finish();
}

fn rt_gate_benches(c: &mut Criterion) {
    bench_spa_capture(c);
    bench_bridge_delivery(c);
    bench_recording_audio(c);
    bench_recording_silence(c);
    bench_spsc_saturated(c);
    bench_rt_log_ring(c);
    bench_passthrough(c);
    bench_cab_bypass_wav(c);
    bench_cab_bypass_nam(c);
    bench_gate_eco_silence_closed(c);
    bench_full_cycle(c);
}

criterion_group! {
    name = rt_gate;
    config = Criterion::default().sample_size(30).noise_threshold(0.05);
    targets = rt_gate_benches
}
criterion_main!(rt_gate);
