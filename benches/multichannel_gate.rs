// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Criterion suite for the standalone multichannel paths introduced by `T4.2`.
//!
//! The canonical `rt_gate` contract certifies the `1→1` hot paths. This
//! supplementary suite measures the new `1→2` amp policy (`L + R` input,
//! stereo output) and the `1→2` neural cabinet policy (`0.5 * (L + R)` input,
//! stereo output) so the Sprint 5 performance ceremony has real coverage of
//! the changed route instead of inferring it from a `1→1` anchor.
//!
//! Every target batches 64 callbacks per Criterion sample (`MICRO_BATCH`), so
//! the per-block latency is the reported value divided by 64, matching the
//! `PIPE_*` convention in [`docs/perf-contract_x86_zen3_laptop.json`].
//!
//! ```sh
//! taskset -c <isolated-cpu> cargo bench --features testing --bench multichannel_gate
//! ```
//!
//! This suite is intentionally **not** part of the `rt_gate` contract: it
//! supplies new-route evidence and must not perturb the certified 13-target
//! manifest without an operator `--save`.

#![cfg(feature = "testing")]

use std::hint::black_box;
use std::time::{Duration, Instant};

use criterion::{Criterion, Throughput, criterion_group, criterion_main};

use nam_audio_pipe::standalone::cabinet::{CabAssetKind, PipeCabNamPayload, build_cab_nam_slot};
use nam_audio_pipe::standalone::cli::GateConfig;
use nam_audio_pipe::standalone::pw_host::RtSwapHarness;
use neural_amp_modeler_rs::SystemSnapshot;
use neural_amp_modeler_rs::loader::dispatcher::build_model;
use neural_amp_modeler_rs::loader::nam_json::parse_nam_json;
use neural_amp_modeler_rs::models::{NamModel, StaticModel};

const SAMPLE_RATE: u32 = 48_000;
const BLOCK: usize = 64;
const MICRO_BATCH: usize = 64;
const WARMUP_BLOCKS: usize = 32;

const AMP_1X1_JSON: &str = r#"{
    "version": "0.6.0",
    "architecture": "Linear",
    "sample_rate": 48000,
    "config": { "receptive_field": 2, "bias": false, "in_channels": 1, "out_channels": 1 },
    "weights": [0.5, 0.0]
}"#;

const AMP_1X2_JSON: &str = r#"{
    "version": "0.6.0",
    "architecture": "Linear",
    "sample_rate": 48000,
    "config": { "receptive_field": 2, "bias": false, "in_channels": 1, "out_channels": 2 },
    "weights": [0.5, 0.0, 0.25, -0.1]
}"#;

const CAB_1X1_JSON: &str = r#"{
    "version": "0.6.0",
    "architecture": "Linear",
    "sample_rate": 48000,
    "config": { "receptive_field": 2, "bias": false, "in_channels": 1, "out_channels": 1 },
    "weights": [0.5, 0.0]
}"#;

const CAB_1X2_JSON: &str = r#"{
    "version": "0.6.0",
    "architecture": "Linear",
    "sample_rate": 48000,
    "config": { "receptive_field": 1, "bias": false, "in_channels": 1, "out_channels": 2 },
    "weights": [0.6, -0.3]
}"#;

fn model(json: &str) -> Box<StaticModel> {
    let data = parse_nam_json(json).expect("parse fixture");
    let mut model = build_model(&data).expect("build model");
    model.prewarm(BLOCK);
    model
}

/// Deterministic stereo excitation with distinct channels.
fn stereo_block(seed: f32) -> ([f32; BLOCK], [f32; BLOCK]) {
    let mut l = [0.0f32; BLOCK];
    let mut r = [0.0f32; BLOCK];
    for i in 0..BLOCK {
        let phase = i as f32 * 0.017_3 + seed;
        l[i] = phase.sin() * 0.5;
        r[i] = (phase * 1.37).cos() * 0.35;
    }
    (l, r)
}

fn install_cab(h: &mut RtSwapHarness, json: &str, name: &str) {
    let sys = SystemSnapshot::capture();
    let slot = build_cab_nam_slot(
        json.as_bytes(),
        CabAssetKind::NamModel,
        name,
        SAMPLE_RATE,
        &sys,
    )
    .expect("build cabinet slot");
    let mut producer = h.attach_cab_nam_channel();
    let generation = h.bump_cab_nam_generation();
    producer
        .push(PipeCabNamPayload::from_slot(generation, slot))
        .expect("install cabinet slot");
}

/// Builds a warmed harness with the optional amp and cabinet, driving warmup
/// blocks so lazy first-touch work is never measured.
fn harness(amp: Option<&str>, cab: Option<(&str, &str)>) -> RtSwapHarness {
    let mut h = RtSwapHarness::new_with_gate_config(SAMPLE_RATE, SAMPLE_RATE, GateConfig::Off)
        .expect("rt harness");
    h.push_load_model(amp.map(model), None, 1.0, 1.0, SAMPLE_RATE);
    if let Some((json, name)) = cab {
        install_cab(&mut h, json, name);
    }
    h.push_input_gain(1.0);
    h.push_output_gain(1.0);
    for index in 0..WARMUP_BLOCKS {
        let (mut l, mut r) = stereo_block(index as f32 * 0.01);
        h.run_callback(&mut l, &mut r, BLOCK);
    }
    h.consume_gc();
    h
}

fn bench_case(c: &mut Criterion, id: &str, amp: Option<&str>, cab: Option<(&str, &str)>) {
    let mut group = c.benchmark_group("PIPE_Multi");
    group.throughput(Throughput::Elements((BLOCK * MICRO_BATCH) as u64));

    let mut h = harness(amp, cab);

    // Preallocate one fresh planar pair per batched callback. The harness
    // processes in place, so a single buffer would feed processed output back
    // into the next callback (decaying toward denormals instead of measuring
    // steady-state audio). Refills happen outside the timed window.
    let mut in_l = [[0.0f32; BLOCK]; MICRO_BATCH];
    let mut in_r = [[0.0f32; BLOCK]; MICRO_BATCH];
    for (index, (l, r)) in in_l.iter_mut().zip(in_r.iter_mut()).enumerate() {
        let (src_l, src_r) = stereo_block(index as f32 * 0.01);
        l.copy_from_slice(&src_l);
        r.copy_from_slice(&src_r);
    }
    h.run_callback(&mut in_l[0], &mut in_r[0], BLOCK);

    group.bench_function(id, |b| {
        b.iter_custom(|iters| {
            let mut total = Duration::ZERO;
            for _ in 0..iters {
                for (index, (l, r)) in in_l.iter_mut().zip(in_r.iter_mut()).enumerate() {
                    let (src_l, src_r) = stereo_block(index as f32 * 0.01);
                    l.copy_from_slice(&src_l);
                    r.copy_from_slice(&src_r);
                }
                let start = Instant::now();
                for (l, r) in in_l.iter_mut().zip(in_r.iter_mut()) {
                    let n = h.run_callback(l, r, BLOCK);
                    black_box(n);
                }
                total += start.elapsed();
            }
            total
        });
    });
    group.finish();
}

fn bench_multichannel(c: &mut Criterion) {
    bench_case(c, "Amp_1x1_64", Some(AMP_1X1_JSON), None);
    bench_case(c, "Amp_1x2_64", Some(AMP_1X2_JSON), None);
    bench_case(
        c,
        "Amp_1x1_Cab_1x1_64",
        Some(AMP_1X1_JSON),
        Some((CAB_1X1_JSON, "cab_1x1.nam")),
    );
    bench_case(
        c,
        "Amp_1x1_Cab_1x2_64",
        Some(AMP_1X1_JSON),
        Some((CAB_1X2_JSON, "cab_1x2.nam")),
    );
    bench_case(
        c,
        "Amp_1x2_Cab_1x2_64",
        Some(AMP_1X2_JSON),
        Some((CAB_1X2_JSON, "cab_1x2.nam")),
    );
}

criterion_group!(benches, bench_multichannel);
criterion_main!(benches);
