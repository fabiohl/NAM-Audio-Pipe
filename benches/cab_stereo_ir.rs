// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Mono-amp cabinet cost evidence for the stereo WAV IR path.
//!
//! A mono amp signal (bit-identical L/R input, so the input stage classifies
//! the stream as mono) runs through a WAV cabinet whose IR is either mono
//! (`MonoAmp_MonoIR_64`: one convolution, mirrored) or distinct per channel
//! (`MonoAmp_StereoIR_64`: two convolutions).
//!
//! Supplementary evidence, not part of the certified `rt_gate` contract: the
//! canonical perf contract rejects any uncontracted Criterion result, so this
//! suite lives in its own target and should run with its own `CRITERION_HOME`.
//!
//! Requires `--features testing`.

#![cfg(feature = "testing")]

use std::hint::black_box;
use std::time::{Duration, Instant};

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use nam_audio_pipe::standalone::cli::GateConfig;
use nam_audio_pipe::standalone::pw_host::RtSwapHarness;
use neural_amp_modeler_rs::dsp::cabsim::adapter::{CabSimAdapter, CabSimPair};
use neural_amp_modeler_rs::dsp::cabsim::conv::ConvEngine;

const SAMPLE_RATE: u32 = 48_000;
const BLOCK: usize = 64;
const MICRO_BATCH: usize = 64;
const PARTITION: usize = 512;
const IR_LEN: usize = 4096;
const SIGNAL_HZ: f32 = 440.0;
const WARMUP_BATCHES: usize = 2;

fn synth_ir(freq: f32, decay: f32) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    (0..IR_LEN)
        .map(|i| {
            let t = i as f32 / sr;
            (std::f32::consts::TAU * freq * t).sin() * (-decay * t).exp()
        })
        .collect()
}

fn cab_pair(ir_l: &[f32], ir_r: &[f32]) -> Box<CabSimPair> {
    let mk = |ir: &[f32]| {
        CabSimAdapter::new(Box::new(ConvEngine::new(ir, PARTITION).expect("conv")))
            .expect("adapter")
    };
    Box::new(CabSimPair {
        l: Box::new(mk(ir_l)),
        r: Box::new(mk(ir_r)),
        sample_rate: SAMPLE_RATE,
        ir_is_mono: ir_l == ir_r,
    })
}

struct MonoBatch {
    source: Vec<f32>,
    l: Vec<Vec<f32>>,
    r: Vec<Vec<f32>>,
}

impl MonoBatch {
    fn new() -> Self {
        let source: Vec<f32> = (0..MICRO_BATCH * BLOCK)
            .map(|i| (std::f32::consts::TAU * SIGNAL_HZ * (i as f32 / SAMPLE_RATE as f32)).sin())
            .collect();
        let mut batch = Self {
            source,
            l: (0..MICRO_BATCH).map(|_| vec![0.0; BLOCK]).collect(),
            r: (0..MICRO_BATCH).map(|_| vec![0.0; BLOCK]).collect(),
        };
        batch.refill();
        batch
    }

    fn refill(&mut self) {
        for index in 0..MICRO_BATCH {
            let src = &self.source[index * BLOCK..(index + 1) * BLOCK];
            self.l[index].copy_from_slice(src);
            self.r[index].copy_from_slice(src);
        }
    }

    fn pair(&mut self, index: usize) -> (&mut [f32], &mut [f32]) {
        (self.l[index].as_mut_slice(), self.r[index].as_mut_slice())
    }
}

fn build_harness(ir_l: &[f32], ir_r: &[f32]) -> RtSwapHarness {
    let mut h = RtSwapHarness::new_with_gate_config(SAMPLE_RATE, SAMPLE_RATE, GateConfig::Off)
        .expect("rt harness");
    h.push_input_gain(1.0);
    h.push_output_gain(1.0);
    h.push_cabsim(Some(cab_pair(ir_l, ir_r)));
    let mut batch = MonoBatch::new();
    for _ in 0..WARMUP_BATCHES {
        batch.refill();
        for index in 0..MICRO_BATCH {
            let (l, r) = batch.pair(index);
            h.run_callback(l, r, BLOCK);
        }
    }
    h
}

fn check_channels(scenario: &str, h: &RtSwapHarness, expect_distinct: bool) {
    let (l, r) = (h.out_l(), h.out_r());
    assert!(
        l.iter().chain(r).all(|s| s.is_finite()),
        "scenario {scenario}: output contains non-finite samples"
    );
    assert!(
        l.iter().any(|s| s.abs() > 1e-6) && r.iter().any(|s| s.abs() > 1e-6),
        "scenario {scenario}: expected non-silent output"
    );
    if expect_distinct {
        assert!(
            l != r,
            "scenario {scenario}: stereo IR must yield distinct L/R (out_l == out_r)"
        );
    } else {
        assert!(
            l == r,
            "scenario {scenario}: mono IR must mirror L into R bit-exactly"
        );
    }
}

fn bench_mono_amp_cab(c: &mut Criterion) {
    let mut group = c.benchmark_group("PIPE_StereoIR");
    group.throughput(Throughput::Elements((BLOCK * MICRO_BATCH) as u64));

    let ir_left = synth_ir(880.0, 14.0);
    let ir_distinct = synth_ir(1760.0, 22.0);
    for (id, ir_right, expect_distinct) in [
        ("MonoAmp_MonoIR_64", ir_left.as_slice(), false),
        ("MonoAmp_StereoIR_64", ir_distinct.as_slice(), true),
    ] {
        let mut h = build_harness(&ir_left, ir_right);
        assert!(
            h.active_cabsim().is_some(),
            "scenario {id}: WAV cabinet did not install"
        );
        assert!(
            h.process_mono(),
            "scenario {id}: mono amp path was not engaged after warm-up"
        );
        let mut batch = MonoBatch::new();
        batch.refill();
        for index in 0..MICRO_BATCH {
            let (l, r) = batch.pair(index);
            h.run_callback(l, r, BLOCK);
        }
        check_channels(id, &h, expect_distinct);

        group.bench_function(id, |b| {
            b.iter_custom(|iters| {
                let mut total = Duration::ZERO;
                for _ in 0..iters {
                    batch.refill();
                    let start = Instant::now();
                    for index in 0..MICRO_BATCH {
                        let (l, r) = batch.pair(index);
                        let n = h.run_callback(l, r, BLOCK);
                        black_box(n);
                    }
                    total += start.elapsed();
                    check_channels(id, &h, expect_distinct);
                }
                total
            });
        });
    }
    group.finish();
}

fn cab_stereo_ir_benches(c: &mut Criterion) {
    bench_mono_amp_cab(c);
}

criterion_group! {
    name = cab_stereo_ir;
    config = Criterion::default().sample_size(30).noise_threshold(0.05);
    targets = cab_stereo_ir_benches
}
criterion_main!(cab_stereo_ir);
