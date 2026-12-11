// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
#![cfg(feature = "testing")]

//! Regression tests for the "mono amp + stereo WAV cabinet IR" case.
//!
//! When the amp produces a mono signal but the cabinet WAV carries distinct
//! L/R impulse responses, the right channel must run the *right* IR instead
//! of a mirrored copy of the left convolver. These tests pin down:
//!
//! - A: mono amp + distinct-IR stereo WAV → output R reflects the R IR.
//! - B: control — identical L/R IR keeps bitwise-identical outputs and is
//!   detected as a mono IR at load time (`ir_is_mono`).
//! - C: gate-closed drain keeps L/R distinct; an active bypass mirrors the
//!   mono dry signal as before.
//! - D: the recording transport (`send_recording_audio`) receives the
//!   distinct L/R buffers produced by the callback.
//! - E: the WAV written by the recording worker is bit-identical to the
//!   callback output, channel by channel, and the published applied cabinet
//!   latency matches the IR latency (io_uring; run with `--ignored`).
//! - F: bypass after a wet stereo render mirrors the dry mono signal and
//!   drops the right-channel IR tap; the cabinet tail decays to silence.
//!
//! Fixtures are generated at runtime via `common::wav_ir` and loaded through
//! the real `load_initial_cabsim` path (policy `Preserved`, so taps are
//! bit-exact). Tap positions: L has `h[0] = 1`, R has `h[TAP] = 1`.
//!
//! The mono detector in `apply_input_stage` needs ~2048 samples of
//! near-identical channels to engage, so mono tests pre-roll enough silent
//! blocks before injecting the impulse.

mod common;

use common::wav_ir::write_stereo_wav_f32;
use common::{DirGuard, ShutdownGuard, TEST_MUTEX, spawn_ready_worker, temp_dir};
use nam_audio_pipe::recording::buffer::AudioMetadata;
use nam_audio_pipe::recording::create_recording_transport;
use nam_audio_pipe::standalone::cli::{GateConfig, IrLevelPolicy};
use nam_audio_pipe::standalone::pw_host::{RtSwapHarness, send_recording_audio};
use nam_audio_pipe::standalone::setup::{load_initial_cabsim, setup_communication_channels};
use neural_amp_modeler_rs::common::spsc::CabSimSwapPayload;
use neural_amp_modeler_rs::dsp::cabsim::adapter::CabSimPair;
use neural_amp_modeler_rs::loader::dispatcher::build_model;
use neural_amp_modeler_rs::loader::nam_json::parse_nam_json;
use neural_amp_modeler_rs::models::StaticModel;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const SAMPLE_RATE: u32 = 48_000;
const BLOCK: usize = 64;
const R_TAP: usize = 7;
const IR_LEN: usize = 64;
const PARTITION: u32 = 64;
/// Blocks of silence needed before the mono detector engages (> 2048 samples).
const MONO_PREROLL_BLOCKS: usize = 48;
const MONO_AMP_JSON: &str = r#"{
    "version": "0.6.0",
    "architecture": "Linear",
    "sample_rate": 48000,
    "config": { "receptive_field": 1, "bias": false },
    "weights": [1.0]
}"#;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_tmp_path(tag: &str) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "nam_pipe_stereo_ir_{tag}_{}_{}.wav",
        std::process::id(),
        seq
    ))
}

fn write_stereo_ir_wav(tag: &str, distinct: bool) -> PathBuf {
    let mut left = vec![0.0f32; IR_LEN];
    let mut right = vec![0.0f32; IR_LEN];
    left[0] = 1.0;
    right[if distinct { R_TAP } else { 0 }] = 1.0;
    let path = unique_tmp_path(tag);
    write_stereo_wav_f32(&path, &left, &right, SAMPLE_RATE).expect("write stereo IR wav");
    path
}

/// Long-tail fixture: L tap at 0, R tap near the end, so the tail outlives
/// the gate-closing latency and keeps the drain path busy.
fn write_long_tail_ir_wav(tag: &str) -> PathBuf {
    const LEN: usize = 6144;
    let mut left = vec![0.0f32; LEN];
    let mut right = vec![0.0f32; LEN];
    left[0] = 1.0;
    right[6000] = 1.0;
    let path = unique_tmp_path(tag);
    write_stereo_wav_f32(&path, &left, &right, SAMPLE_RATE).expect("write long-tail IR wav");
    path
}

/// Loads the stereo WAV through the production `load_initial_cabsim` path and
/// returns the pair published through the SPSC channel.
fn load_pair_via_prod_path(wav_path: &std::path::Path, partition: u32) -> Box<CabSimPair> {
    let mut channels = setup_communication_channels().expect("spsc channels");
    let _initial = load_initial_cabsim(
        Some(wav_path),
        partition,
        false,
        IrLevelPolicy::Preserved,
        &mut channels.cabsim_producer,
    )
    .expect("load_initial_cabsim")
    .expect("IR must load");
    let payload: Box<CabSimSwapPayload> = channels
        .cabsim_consumer
        .pop()
        .expect("pair payload must be published");
    payload.pair.expect("payload carries the pair")
}

fn mono_harness(gate: GateConfig) -> RtSwapHarness {
    let data = parse_nam_json(MONO_AMP_JSON).expect("parse mono amp json");
    let model: Box<StaticModel> = build_model(&data).expect("build mono amp model");
    let mut harness =
        RtSwapHarness::new_with_gate_config(SAMPLE_RATE, SAMPLE_RATE, gate).expect("harness");
    harness.push_input_gain(1.0);
    harness.push_output_gain(1.0);
    harness.push_load_model(Some(model), None, 1.0, 1.0, SAMPLE_RATE);
    harness
}

/// Runs `blocks` blocks: a silent mono pre-roll (lets the detector lock onto
/// the mono signal), then one block with a unit impulse, then silence.
fn run_impulse(
    harness: &mut RtSwapHarness,
    pre_roll_blocks: usize,
    post_blocks: usize,
) -> (Vec<f32>, Vec<f32>) {
    let mut out_l = Vec::with_capacity((pre_roll_blocks + 1 + post_blocks) * BLOCK);
    let mut out_r = Vec::with_capacity((pre_roll_blocks + 1 + post_blocks) * BLOCK);
    let total = pre_roll_blocks + 1 + post_blocks;
    for b in 0..total {
        let mut l = [0.0f32; BLOCK];
        let mut r = [0.0f32; BLOCK];
        if b == pre_roll_blocks {
            l[0] = 1.0;
            r[0] = 1.0;
        }
        harness.run_callback(&mut l, &mut r, BLOCK);
        out_l.extend_from_slice(harness.out_l());
        out_r.extend_from_slice(harness.out_r());
    }
    (out_l, out_r)
}

fn peak_index(buf: &[f32]) -> usize {
    buf.iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
        .map(|(i, _)| i)
        .expect("non-empty buffer")
}

#[test]
fn t_a_mono_amp_stereo_ir_preserves_right_channel() {
    let wav = write_stereo_ir_wav("a", true);
    let pair = load_pair_via_prod_path(&wav, PARTITION);
    assert!(
        !pair.ir_is_mono,
        "distinct L/R IR taps must be detected as stereo"
    );
    // The declared cabinet latency is a property of the shared partition size,
    // not of the IR contents; both channels must report the same value.
    assert_eq!(
        pair.l.latency_samples(),
        pair.r.latency_samples(),
        "L and R adapters must declare identical latency"
    );
    let cab_latency = pair.l.latency_samples();

    let mut harness = mono_harness(GateConfig::Off);
    harness.push_cabsim(Some(pair));

    let (out_l, out_r) = run_impulse(&mut harness, MONO_PREROLL_BLOCKS, 8);
    let peak_l = peak_index(&out_l);
    let peak_r = peak_index(&out_r);
    let pre_roll = MONO_PREROLL_BLOCKS * BLOCK;
    assert_eq!(
        peak_l,
        pre_roll + cab_latency,
        "left peak must sit at pre_roll + cabinet latency"
    );
    assert_eq!(
        peak_r,
        pre_roll + cab_latency + R_TAP,
        "right channel must fire the right IR tap at the same cabinet latency \
         plus the tap offset (L peak at {peak_l}, R peak at {peak_r})"
    );
    let _ = std::fs::remove_file(&wav);
}

#[test]
fn t_b_mono_ir_control_outputs_bitwise_identical() {
    let wav = write_stereo_ir_wav("b", false);
    let pair = load_pair_via_prod_path(&wav, PARTITION);
    assert!(pair.ir_is_mono, "identical L/R IR must be detected as mono");

    let mut harness = mono_harness(GateConfig::Off);
    harness.push_cabsim(Some(pair));

    let (out_l, out_r) = run_impulse(&mut harness, MONO_PREROLL_BLOCKS, 8);
    assert_eq!(
        out_l.len(),
        out_r.len(),
        "control: equal-length outputs expected"
    );
    assert_eq!(out_l, out_r, "mono IR must mirror L into R bitwise");
    let _ = std::fs::remove_file(&wav);
}

#[test]
fn t_c_gate_closed_drain_keeps_channels_distinct_and_bypass_mirrors() {
    // Part 1: bypass — dry mono must be mirrored on both channels.
    let wav = write_stereo_ir_wav("c1", true);
    let pair = load_pair_via_prod_path(&wav, PARTITION);
    let mut harness = mono_harness(GateConfig::Off);
    harness.push_cabsim(Some(pair));
    harness.set_cab_bypass(true);
    let (out_l, out_r) = run_impulse(&mut harness, MONO_PREROLL_BLOCKS, 2);
    assert_eq!(
        out_l, out_r,
        "bypassed cabinet must emit the mono dry signal mirrored on both channels"
    );

    // Part 2: gate forced shut — the drained tail must keep L/R distinct.
    let wav2 = write_long_tail_ir_wav("c2");
    let pair2 = load_pair_via_prod_path(&wav2, 128);
    let mut drained = mono_harness(GateConfig::from_open_db(-30.0));
    drained.push_cabsim(Some(pair2));
    let (out_l, out_r) = run_impulse(&mut drained, 0, 120);
    // The R tap fires at 128 (partition latency) + 6000 once the gate has
    // closed and the cabinet tail is draining; the L channel is silent there.
    let tap = 128 + 6000;
    assert!(
        out_r[tap].abs() > 0.0,
        "right channel must fire the right IR tap inside the drained tail (|r[{tap}]| = {})",
        out_r[tap].abs()
    );
    assert_eq!(
        out_l[tap], 0.0,
        "left channel must stay silent at the R tap index during the drain"
    );

    let _ = std::fs::remove_file(&wav);
    let _ = std::fs::remove_file(&wav2);
}

#[test]
fn t_d_recording_receives_distinct_channels() {
    let wav = write_stereo_ir_wav("d", true);
    let pair = load_pair_via_prod_path(&wav, PARTITION);
    let mut harness = mono_harness(GateConfig::Off);
    harness.push_cabsim(Some(pair));

    let (mut sender, mut receiver) = create_recording_transport();
    let total = MONO_PREROLL_BLOCKS + 9;
    for b in 0..total {
        let mut l = [0.0f32; BLOCK];
        let mut r = [0.0f32; BLOCK];
        if b == MONO_PREROLL_BLOCKS {
            l[0] = 1.0;
            r[0] = 1.0;
        }
        harness.run_callback(&mut l, &mut r, BLOCK);
        send_recording_audio(&mut sender, BLOCK, harness.out_l(), harness.out_r(), None);
    }

    let mut rec_l = Vec::new();
    let mut rec_r = Vec::new();
    while let Some(in_flight) = receiver.pool_consumer_mut().try_pop() {
        if in_flight.is_control() {
            let _ = in_flight.release();
            continue;
        }
        let block = in_flight.block();
        let data = block.as_slice();
        let half = data.len() / 2;
        rec_l.extend_from_slice(&data[..half]);
        rec_r.extend_from_slice(&data[half..]);
        let _ = in_flight.release();
    }

    assert_eq!(rec_l.len(), total * BLOCK, "all recorded frames present");
    assert_eq!(rec_l.len(), rec_r.len());
    assert!(
        rec_l.iter().zip(rec_r.iter()).any(|(l, r)| l != r),
        "recording transport must receive distinct L/R when the IR is stereo"
    );
    assert!(
        rec_r.iter().any(|&s| s != 0.0),
        "right channel must carry the right-IR response in the recording path"
    );
    let _ = std::fs::remove_file(&wav);
}

fn run_script(
    harness: &mut RtSwapHarness,
    blocks: usize,
    impulse_block: Option<usize>,
) -> (Vec<f32>, Vec<f32>) {
    let mut out_l = Vec::with_capacity(blocks * BLOCK);
    let mut out_r = Vec::with_capacity(blocks * BLOCK);
    for b in 0..blocks {
        let mut l = [0.0f32; BLOCK];
        let mut r = [0.0f32; BLOCK];
        if impulse_block == Some(b) {
            l[0] = 1.0;
            r[0] = 1.0;
        }
        harness.run_callback(&mut l, &mut r, BLOCK);
        out_l.extend_from_slice(harness.out_l());
        out_r.extend_from_slice(harness.out_r());
    }
    (out_l, out_r)
}

fn find_wav_in(dir: &std::path::Path) -> PathBuf {
    std::fs::read_dir(dir)
        .expect("read capture dir")
        .map(|e| e.expect("dir entry").path())
        .find(|p| p.extension().is_some_and(|ext| ext == "wav"))
        .expect("recording worker must create a WAV file")
}

#[test]
#[ignore = "requires io_uring support"]
fn t_e_recording_wav_file_is_bit_identical_to_callback_output() {
    let _lock = TEST_MUTEX.lock().unwrap();
    let _sd = ShutdownGuard::new();
    let dir = temp_dir();
    let _guard = DirGuard::new(dir.clone());

    let wav = write_stereo_ir_wav("e", true);
    let pair = load_pair_via_prod_path(&wav, PARTITION);
    let cab_latency = pair.l.latency_samples();
    let mut harness = mono_harness(GateConfig::Off);
    harness.push_cabsim(Some(pair));

    let (mut sender, receiver) = create_recording_transport();
    let (handle, _status, _failed) = spawn_ready_worker(receiver, &dir);
    assert!(
        sender.try_push_metadata(AudioMetadata {
            sample_rate: SAMPLE_RATE as f32,
            bit_depth: 32,
            channels: 2,
        }),
        "metadata push should succeed"
    );

    let total = MONO_PREROLL_BLOCKS + 9;
    let mut expected_l = Vec::with_capacity(total * BLOCK);
    let mut expected_r = Vec::with_capacity(total * BLOCK);
    for b in 0..total {
        let mut l = [0.0f32; BLOCK];
        let mut r = [0.0f32; BLOCK];
        if b == MONO_PREROLL_BLOCKS {
            l[0] = 1.0;
            r[0] = 1.0;
        }
        harness.run_callback(&mut l, &mut r, BLOCK);
        send_recording_audio(&mut sender, BLOCK, harness.out_l(), harness.out_r(), None);
        expected_l.extend_from_slice(harness.out_l());
        expected_r.extend_from_slice(harness.out_r());
    }
    assert_eq!(
        harness.applied_cab_latency() as usize,
        cab_latency,
        "published applied cabinet latency must match the IR latency"
    );
    assert!(
        sender.try_push_stream_stop(),
        "StreamStop push should succeed"
    );
    handle
        .join()
        .expect("recording I/O thread must not panic")
        .expect("StreamStop must finalize the WAV");

    let wav_path = find_wav_in(&dir);
    let mut reader = hound::WavReader::open(&wav_path).expect("open recorded WAV");
    let spec = reader.spec();
    assert_eq!(spec.channels, 2, "recorded WAV must be stereo");
    assert_eq!(spec.sample_rate, SAMPLE_RATE, "recorded WAV sample rate");
    assert_eq!(spec.bits_per_sample, 32, "recorded WAV bit depth");
    assert_eq!(spec.sample_format, hound::SampleFormat::Float);
    let samples: Vec<f32> = reader
        .samples::<f32>()
        .map(|s| s.expect("decode recorded sample"))
        .collect();
    assert_eq!(
        samples.len(),
        2 * expected_l.len(),
        "every callback frame must be persisted"
    );
    for (i, (&el, &er)) in expected_l.iter().zip(expected_r.iter()).enumerate() {
        assert_eq!(
            samples[2 * i].to_bits(),
            el.to_bits(),
            "left frame {i} must match the callback output bitwise"
        );
        assert_eq!(
            samples[2 * i + 1].to_bits(),
            er.to_bits(),
            "right frame {i} must match the callback output bitwise"
        );
    }

    let file_l: Vec<f32> = samples.iter().step_by(2).copied().collect();
    let file_r: Vec<f32> = samples.iter().skip(1).step_by(2).copied().collect();
    let pre_roll = MONO_PREROLL_BLOCKS * BLOCK;
    assert_eq!(
        peak_index(&file_l),
        pre_roll + cab_latency,
        "file left channel must carry the L IR at the cabinet latency"
    );
    assert_eq!(
        peak_index(&file_r),
        pre_roll + cab_latency + R_TAP,
        "file right channel must carry the R IR tap"
    );
    let _ = std::fs::remove_file(&wav);
}

#[test]
fn t_f_bypass_after_wet_stereo_mirrors_dry_and_drops_right_tap() {
    let wav = write_stereo_ir_wav("f", true);
    let pair = load_pair_via_prod_path(&wav, PARTITION);
    let mut harness = mono_harness(GateConfig::Off);
    harness.push_cabsim(Some(pair));

    let (wet_l, wet_r) = run_impulse(&mut harness, MONO_PREROLL_BLOCKS, 8);
    assert_ne!(
        wet_l, wet_r,
        "wet stereo phase must keep the channels distinct"
    );

    harness.set_cab_bypass(true);
    let (settle_l, settle_r) = run_script(&mut harness, 32, None);
    assert!(
        settle_l.iter().all(|&s| s == 0.0) && settle_r.iter().all(|&s| s == 0.0),
        "after bypass settles, the wet cabinet tail must have decayed to silence"
    );

    let (dry_l, dry_r) = run_script(&mut harness, 8, Some(0));
    assert_eq!(
        dry_l, dry_r,
        "steady bypass after wet stereo must mirror the mono dry signal bitwise"
    );
    let peak_l = peak_index(&dry_l);
    assert!(
        dry_l[peak_l].abs() > 0.5,
        "dry impulse must pass through the bypass path"
    );
    let tap = peak_l + R_TAP;
    assert_eq!(
        dry_r[tap], dry_l[tap],
        "bypass must not emit the right-channel IR tap at offset {R_TAP}"
    );
}
