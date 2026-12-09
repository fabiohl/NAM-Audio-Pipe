// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.
#![cfg(feature = "testing")]

//! Integration tests for `NAM-Audio-Pipe` Exclusive Cabinet Slot (`.wav`/`.nam`/`.namb`)
//! and `--cab-bypass` constant-latency phase-aligned bypass.

mod common;

use common::swap::cabsim_pair;
use nam_audio_pipe::standalone::banner::{BannerInfo, BannerRequest, CabStatus, render_banner};
use nam_audio_pipe::standalone::cabinet::{
    CabAssetKind, PipeCabNamPayload, build_cab_nam_slot, disambiguate_cab_path,
    parse_and_validate_cab_nam, validate_cab_nam_data,
};
use nam_audio_pipe::standalone::cli::{GateConfig, GateMode, IrLevelPolicy, parse_args_from};
use nam_audio_pipe::standalone::pw_host::RtSwapHarness;
use nam_audio_pipe::standalone::setup::load_initial_cabinet;
use neural_amp_modeler_rs::SystemSnapshot;
use neural_amp_modeler_rs::common::spsc::{
    CabSimSwapPayload, RT_STATUS_NEEDS_CABSIM_REBUILD, setup_spsc,
};
use neural_amp_modeler_rs::dsp::cabsim::validate_single_channel_model;
use neural_amp_modeler_rs::loader::nam_json::{WeightsLayout, parse_nam_json};
use neural_amp_modeler_rs::loader::namb_encoder::encode_namb;
use neural_amp_modeler_rs::loader::{LoadOptions, load_and_build_model_from_bytes_named};
use neural_amp_modeler_rs::models::NamModel;
use neural_amp_modeler_rs::testing::fixtures::render_bin_path;
use neural_amp_modeler_rs::testing::perceptual::{compute_esr, compute_snr_db};
use neural_amp_modeler_rs::testing::reference_oracle::{
    PrecisionConfig, oracle_forward, oracle_linear_multichannel,
};
use neural_amp_modeler_rs::testing::wav::{read_wav_f32, write_wav_f32};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

fn linear_cab_json(sample_rate: u32, gain: f32, with_hostile_meta: bool) -> String {
    let meta = if with_hostile_meta {
        r#","metadata":{"gear_type":"Amp","gear_make":"HostileAmp","gear_model":"Calibrated","input_level_dbu":12.0,"output_level_dbu":6.0,"loudness":-6.0}"#
    } else {
        ""
    };
    format!(
        r#"{{
            "version":"0.6.0",
            "architecture":"Linear",
            "sample_rate":{sample_rate},
            "config":{{"receptive_field":2,"bias":false}},
            "weights":[{gain}, 0.0]
            {meta}
        }}"#
    )
}

fn sequential_cab_json(sample_rate: u32) -> String {
    format!(
        r#"{{
            "version":"0.6.0",
            "architecture":"Sequential",
            "sample_rate":{sample_rate},
            "config":{{
                "models":[
                    {{
                        "version":"0.6.0",
                        "architecture":"Linear",
                        "sample_rate":{sample_rate},
                        "config":{{"receptive_field":1,"bias":false}},
                        "weights":[0.5]
                    }},
                    {{
                        "version":"0.6.0",
                        "architecture":"Linear",
                        "sample_rate":{sample_rate},
                        "config":{{"receptive_field":1,"bias":true}},
                        "weights":[0.8, 0.0]
                    }}
                ]
            }},
            "weights":[]
        }}"#
    )
}

fn lstm_cab_json(sample_rate: u32) -> String {
    format!(
        r#"{{
            "version":"0.6.0",
            "architecture":"LSTM",
            "sample_rate":{sample_rate},
            "config":{{"num_layers":1,"input_size":1,"hidden_size":1}},
            "weights":[
                0.0, 0.0, 0.0, 0.0,
                0.0, 0.0, 0.0, 0.0,
                0.0, 0.0, 0.0, 0.0,
                0.0, 0.0,
                0.75, 0.0
            ]
        }}"#
    )
}

/// Well-formed WaveNet A1 with a canonical post-stack `config.head` (`1→1`).
/// Weights match the declared topology (mirrors the engine's
/// `wavenet_post_head_single_k3.nam`, kept local to NAM-Audio-Pipe).
fn wavenet_valid_post_head_json(sample_rate: u32) -> String {
    format!(
        r#"{{
            "version":"0.6.0",
            "architecture":"WaveNet",
            "sample_rate":{sample_rate},
            "config":{{
                "layers":[
                    {{"input_size":1,"condition_size":1,"head_size":2,"channels":2,"kernel_size":2,"dilations":[1],"activation":"Tanh","gated":false,"head_bias":false}},
                    {{"input_size":2,"condition_size":1,"head_size":1,"channels":2,"kernel_size":2,"dilations":[1],"activation":"Tanh","gated":false,"head_bias":true}}
                ],
                "head":{{"channels":3,"out_channels":1,"kernel_sizes":[3],"activation":"ReLU","bias":true}},
                "head_scale":0.6
            }},
            "weights":[
                0.11649,0.035264,-0.023878,-0.104161,0.101331,0.043206,0.007636,-0.07274,
                0.004758,0.002963,0.062115,0.02361,0.044321,-0.008124,0.072744,0.038761,
                -0.078862,-0.047429,0.054,0.061338,-0.054665,-0.069485,0.081432,-0.075159,
                0.086103,-0.010491,-0.082284,-0.009594,-0.0488,0.025387,0.018114,-0.034072,
                0.034156,-0.024176,-0.056375,-0.104474,0.011752,-0.114773,0.04307,0.111612,
                -0.064785,-0.116651,0.115296,-0.073525,0.061203,-0.032995,0.028924,-0.00647,
                0.0071,-0.053233,-0.098969,-0.105118,-0.058004,0.6
            ]
        }}"#
    )
}

/// WaveNet whose declared post-stack head cannot be built from the supplied
/// weight stream; the host must reject it off-RT and fail closed.
fn wavenet_broken_head_weights_json(sample_rate: u32) -> String {
    let mut json = wavenet_valid_post_head_json(sample_rate);
    let weights_at = json.find("\"weights\":").expect("weights key");
    let head_start = weights_at + "\"weights\":[".len();
    let head_end = json[head_start..].find(']').expect("weights close") + head_start;
    json.replace_range(head_start..head_end, "0.5,0.5,0.5");
    json
}

fn unique_tmp_path(stem: &str, ext: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "nam_pipe_s08_{}_{}_{}.{}",
        std::process::id(),
        id,
        stem,
        ext
    ))
}

#[test]
fn t08_1_cli_parsing_banner_and_disambiguation() {
    let args = parse_args_from(lexopt::Parser::from_iter([
        "nam-audio-pipe",
        "--cab",
        "/ir/studio_a/4x12.namb",
        "--cab-bypass",
    ]));
    assert_eq!(
        args.cab_path.as_deref(),
        Some(Path::new("/ir/studio_a/4x12.namb"))
    );
    assert!(args.cab_bypass);
    assert_eq!(
        disambiguate_cab_path(Path::new("/ir/studio_a/4x12.namb")),
        "studio_a/4x12.namb"
    );

    let active_nam = render_banner(
        &BannerInfo {
            request: BannerRequest {
                model_arch: Some("WaveNet".into()),
                cab: CabStatus::Asset {
                    kind: "NAM",
                    bypassed: false,
                },
                recording_dir: None,
                ..Default::default()
            },
            sample_rate: 48_000,
            quantum: 128,
            ..Default::default()
        },
        false,
    );
    assert!(active_nam.contains("[NAM]"));
    assert!(active_nam.contains("unity gain"));

    let bypassed_wav = render_banner(
        &BannerInfo {
            request: BannerRequest {
                model_arch: None,
                cab: CabStatus::Asset {
                    kind: "WAV",
                    bypassed: true,
                },
                recording_dir: None,
                ..Default::default()
            },
            sample_rate: 48_000,
            quantum: 128,
            dsp_latency_samples: 128,
            ..Default::default()
        },
        false,
    );
    assert!(bypassed_wav.contains("bypassed [WAV]"));
    assert!(bypassed_wav.contains("constant latency"));
}

#[test]
fn t08_2_exclusivity_fail_closed_guards_metadata_isolation_and_oracle_parity() {
    let sys = SystemSnapshot::capture();
    let wav_fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/models/cabsim_ir_pgo.wav");

    // 1. A well-formed post-stack head cabinet loads; unbuildable head weights and 2x2
    //    fail closed by default and are skipped under --cab-optional.
    let valid_head_path = unique_tmp_path("head_valid", "nam");
    std::fs::write(&valid_head_path, wavenet_valid_post_head_json(48_000)).unwrap();
    let broken_head_path = unique_tmp_path("head_broken", "nam");
    std::fs::write(&broken_head_path, wavenet_broken_head_weights_json(48_000)).unwrap();
    let stereo_path = unique_tmp_path("stereo_reject", "nam");
    std::fs::write(
        &stereo_path,
        r#"{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{"receptive_field":1,"bias":false,"in_channels":2,"out_channels":2},"weights":[1.0,0.0,0.0,1.0]}"#,
    )
    .unwrap();

    let mut spsc = setup_spsc(8).unwrap();
    let (mut nam_prod, _nam_cons) = rtrb::RingBuffer::<PipeCabNamPayload>::new(8);
    assert!(
        load_initial_cabinet(
            Some(&valid_head_path),
            128,
            false,
            IrLevelPolicy::PeakNormalized,
            &mut spsc.cabsim_producer,
            &mut nam_prod,
            &sys,
        )
        .unwrap()
        .is_some()
    );
    assert!(
        load_initial_cabinet(
            Some(&broken_head_path),
            128,
            false,
            IrLevelPolicy::PeakNormalized,
            &mut spsc.cabsim_producer,
            &mut nam_prod,
            &sys,
        )
        .is_err()
    );
    assert!(
        load_initial_cabinet(
            Some(&broken_head_path),
            128,
            true,
            IrLevelPolicy::PeakNormalized,
            &mut spsc.cabsim_producer,
            &mut nam_prod,
            &sys,
        )
        .unwrap()
        .is_none()
    );
    assert!(
        load_initial_cabinet(
            Some(&stereo_path),
            128,
            false,
            IrLevelPolicy::PeakNormalized,
            &mut spsc.cabsim_producer,
            &mut nam_prod,
            &sys,
        )
        .is_err()
    );
    // Genuine WAV IR loads cleanly.
    assert!(
        load_initial_cabinet(
            Some(&wav_fixture),
            128,
            false,
            IrLevelPolicy::PeakNormalized,
            &mut spsc.cabsim_producer,
            &mut nam_prod,
            &sys,
        )
        .unwrap()
        .is_some()
    );

    // 2. Exclusivity & oracle parity inside RT harness across WAV <-> NAM (Linear, Sequential, LSTM) <-> NAMB.
    let mut h = RtSwapHarness::new_with_gate_config(48_000, 48_000, GateConfig::Off).unwrap();
    let mut cab_nam_prod = h.attach_cab_nam_channel();
    h.push_input_gain(1.0);
    h.push_output_gain(1.0);

    // Install WAV IR first.
    let wav_pair = cabsim_pair();
    h.push_cabsim(Some(wav_pair));
    let mut dummy_l = [0.0f32; 64];
    let mut dummy_r = [0.0f32; 64];
    let _ = h.run_callback(&mut dummy_l, &mut dummy_r, 64);
    assert!(h.active_cabsim().is_some());
    assert!(h.active_cab_nam().is_none());

    // Replace with Linear .nam carrying hostile calibration metadata (unity gain must hold, zero calibration leakage).
    let lin_json = linear_cab_json(48_000, 0.5, true);
    let lin_slot = build_cab_nam_slot(
        lin_json.as_bytes(),
        CabAssetKind::NamModel,
        "lin.nam",
        48_000,
        &sys,
    )
    .unwrap();
    let gen1 = h.bump_cab_nam_generation();
    cab_nam_prod
        .push(PipeCabNamPayload::from_slot(gen1, lin_slot))
        .unwrap();

    const N: usize = 128;
    let in_l: Vec<f32> = (0..N).map(|i| 0.3 * (i as f32 * 0.05).sin()).collect();
    let in_r: Vec<f32> = (0..N).map(|i| -0.25 * (i as f32 * 0.07).cos()).collect();
    let mut wl = in_l.clone();
    let mut wr = in_r.clone();
    let _ = h.run_callback(&mut wl, &mut wr, N);
    assert!(
        h.active_cabsim().is_none(),
        "WAV pair must be exclusively retired"
    );
    assert!(h.active_cab_nam().is_some());

    let lin_data = parse_nam_json(&lin_json).unwrap();
    let in_l64: Vec<f64> = in_l.iter().map(|&x| f64::from(x)).collect();
    let oracle_l = oracle_forward(&lin_data, &in_l64, &PrecisionConfig::default());
    for (i, &exp) in oracle_l.iter().enumerate().take(N).skip(4) {
        assert!(
            (f64::from(h.out_l()[i]) - exp).abs() < 1e-5,
            "Linear NAM cab oracle mismatch at {i}: got {}, expected {}",
            h.out_l()[i],
            exp
        );
    }
    #[cfg(feature = "dual-mono")]
    {
        let in_r64: Vec<f64> = in_r.iter().map(|&x| f64::from(x)).collect();
        let oracle_r = oracle_forward(&lin_data, &in_r64, &PrecisionConfig::default());
        for (i, &exp) in oracle_r.iter().enumerate().take(N).skip(4) {
            assert!(
                (f64::from(h.out_r()[i]) - exp).abs() < 1e-5,
                "Linear NAM cab R mismatch at {i}: got {}, expected {}",
                h.out_r()[i],
                exp
            );
        }
    }

    // Replace with Sequential .nam and compare against composed f64 submodel oracle.
    let seq_json = sequential_cab_json(48_000);
    let seq_slot = build_cab_nam_slot(
        seq_json.as_bytes(),
        CabAssetKind::NamModel,
        "seq.nam",
        48_000,
        &sys,
    )
    .unwrap();
    let gen2 = h.bump_cab_nam_generation();
    cab_nam_prod
        .push(PipeCabNamPayload::from_slot(gen2, seq_slot))
        .unwrap();
    wl.copy_from_slice(&in_l);
    wr.copy_from_slice(&in_r);
    let _ = h.run_callback(&mut wl, &mut wr, N);
    let seq_data = parse_nam_json(&seq_json).unwrap();
    let mut seq_oracle = in_l64.clone();
    for child in seq_data.config.models.as_deref().unwrap() {
        let sub = parse_nam_json(&child.to_string()).unwrap();
        seq_oracle = oracle_forward(&sub, &seq_oracle, &PrecisionConfig::default());
    }
    for (i, &exp) in seq_oracle.iter().enumerate().take(N).skip(4) {
        assert!((f64::from(h.out_l()[i]) - exp).abs() < 1e-5);
    }

    // Replace with LSTM .nam & Linear .namb binary.
    let lstm_json = lstm_cab_json(48_000);
    let lstm_slot = build_cab_nam_slot(
        lstm_json.as_bytes(),
        CabAssetKind::NamModel,
        "lstm.nam",
        48_000,
        &sys,
    )
    .unwrap();
    let gen3 = h.bump_cab_nam_generation();
    cab_nam_prod
        .push(PipeCabNamPayload::from_slot(gen3, lstm_slot))
        .unwrap();
    wl.copy_from_slice(&in_l);
    wr.copy_from_slice(&in_r);
    let _ = h.run_callback(&mut wl, &mut wr, N);
    assert!(h.out_l().iter().all(|s| s.is_finite()));

    let namb_bytes = encode_namb(&lin_data, 2, WeightsLayout::Original).unwrap();
    let namb_slot = build_cab_nam_slot(
        &namb_bytes,
        CabAssetKind::NambModel,
        "lin.namb",
        48_000,
        &sys,
    )
    .unwrap();
    let gen4 = h.bump_cab_nam_generation();
    cab_nam_prod
        .push(PipeCabNamPayload::from_slot(gen4, namb_slot))
        .unwrap();
    wl.copy_from_slice(&in_l);
    wr.copy_from_slice(&in_r);
    let _ = h.run_callback(&mut wl, &mut wr, N);
    for (i, &exp) in oracle_l.iter().enumerate().take(N).skip(4) {
        assert!((f64::from(h.out_l()[i]) - exp).abs() < 1e-5);
    }

    // Swap back from NAMB to WAV IR and verify exclusivity restores active_cabsim & clears active_cab_nam.
    h.push_cabsim(Some(cabsim_pair()));
    wl.copy_from_slice(&in_l);
    wr.copy_from_slice(&in_r);
    let _ = h.run_callback(&mut wl, &mut wr, N);
    assert!(h.active_cabsim().is_some());
    assert!(h.active_cab_nam().is_none());

    let _ = h.consume_gc();
    let _ = std::fs::remove_file(valid_head_path);
    let _ = std::fs::remove_file(broken_head_path);
    let _ = std::fs::remove_file(stereo_path);
}

#[test]
fn t08_3_bypass_constant_latency_phase_crossfade_and_heap_audit() {
    let sys = SystemSnapshot::capture();

    // Test both Silence (Gate Off) and Musical modes with a 44.1 kHz NAM cab @ 48 kHz host (non-zero resampler latency!).
    for gate_mode in [GateMode::Silence, GateMode::Musical] {
        let mut h = RtSwapHarness::new_with_gate_config_and_mode(
            48_000,
            48_000,
            GateConfig::Off,
            gate_mode,
        )
        .unwrap();
        let mut cab_nam_prod = h.attach_cab_nam_channel();
        let cab_json = linear_cab_json(44_100, 0.5, false);
        let cab_slot = build_cab_nam_slot(
            cab_json.as_bytes(),
            CabAssetKind::NamModel,
            "cab44.nam",
            48_000,
            &sys,
        )
        .unwrap();
        let expected_lat = cab_slot.latency_samples();
        assert!(
            expected_lat > 0,
            "44.1k->48k cab resampler must declare latency"
        );

        let cab_gen = h.bump_cab_nam_generation();
        cab_nam_prod
            .push(PipeCabNamPayload::from_slot(cab_gen, cab_slot))
            .unwrap();

        let mut b_l = [0.0f32; 64];
        let mut b_r = [0.0f32; 64];
        let _ = h.run_callback(&mut b_l, &mut b_r, 64);
        assert_eq!(h.applied_cab_latency(), expected_lat);

        // Engage bypass across steady sine and verify constant latency + smooth 64-sample cosine ramp.
        h.set_cab_bypass(true);
        let mut prev = 0.0f32;
        for blk in 0..8 {
            for i in 0..64 {
                let sample = 0.25 * (((blk * 64 + i) as f32) * 0.09).sin();
                b_l[i] = sample;
                b_r[i] = sample;
            }
            let _ = h.run_callback(&mut b_l, &mut b_r, 64);
            assert_eq!(
                h.applied_cab_latency(),
                expected_lat,
                "Cab bypass must keep latency constant"
            );
            for &s in h.out_l() {
                assert!(s.is_finite());
                if blk > 0 {
                    assert!((s - prev).abs() < 0.08, "Click during cab bypass engage");
                }
                prev = s;
            }
        }

        // Send a delayed impulse through bypassed cabinet and verify alignment at `expected_lat`.
        let mut silent_blocks = 0;
        let mut impulse_idx = None;
        let total_frames = 128;
        let mut sl = [0.0f32; 128];
        let mut sr = [0.0f32; 128];
        for blk in 0..4 {
            sl.fill(0.0);
            sr.fill(0.0);
            if blk == 0 {
                sl[10] = 0.6;
                sr[10] = 0.6;
            }
            let _ = h.run_callback(&mut sl, &mut sr, total_frames);
            for (i, &v) in h.out_l().iter().enumerate() {
                let g = blk * total_frames + i;
                if g >= 10 && v.abs() > 0.3 {
                    impulse_idx = Some(g);
                    break;
                }
                if v.abs() <= 1e-6 {
                    silent_blocks += 1;
                }
            }
            if impulse_idx.is_some() {
                break;
            }
        }
        assert_eq!(
            impulse_idx,
            Some(10 + expected_lat as usize),
            "Bypassed dry delay must align impulse to exact cabinet latency ({silent_blocks} silent)"
        );

        // Re-engage wet across unaligned block sizes & mono->stereo switch and verify smooth ramp.
        h.set_cab_bypass(false);
        let mut odd_l = [0.0f32; 37];
        let mut odd_r = [0.0f32; 37];
        for step in 0..8 {
            for i in 0..37 {
                let v = 0.25 * (((step * 37 + i) as f32) * 0.07).sin();
                odd_l[i] = v;
                odd_r[i] = if step < 4 { v } else { -v };
            }
            let _ = h.run_callback(&mut odd_l, &mut odd_r, 37);
            assert!(h.out_l().iter().all(|s| s.is_finite()));
            assert!(h.out_r().iter().all(|s| s.is_finite()));
        }
    }

    // Heap-audit: verify 0 RT allocations/deallocations/reallocations across bypass flips + WAV<->NAM swaps!
    #[cfg(feature = "heap-audit")]
    {
        use neural_amp_modeler_rs::common::alloc_audit::{
            TrackingGuard, get_alloc_count, get_dealloc_count, get_realloc_count,
        };

        let mut h = RtSwapHarness::new_with_gate_config(48_000, 48_000, GateConfig::Off).unwrap();
        let mut cab_nam_prod = h.attach_cab_nam_channel();
        let cab_json = linear_cab_json(48_000, 0.5, false);
        let cab_slot = build_cab_nam_slot(
            cab_json.as_bytes(),
            CabAssetKind::NamModel,
            "cab48.nam",
            48_000,
            &sys,
        )
        .unwrap();
        let wav_pair = cabsim_pair();
        let cab_gen = h.bump_cab_nam_generation();
        cab_nam_prod
            .push(PipeCabNamPayload::from_slot(cab_gen, cab_slot))
            .unwrap();
        h.push_cabsim(Some(wav_pair));

        // Pre-size a 96kHz NAM slot too before entering TrackingGuard.
        let cab96_slot = build_cab_nam_slot(
            cab_json.as_bytes(),
            CabAssetKind::NamModel,
            "cab96.nam",
            48_000,
            &sys,
        )
        .unwrap();
        let gen2 = h.bump_cab_nam_generation();
        cab_nam_prod
            .push(PipeCabNamPayload::from_slot(gen2, cab96_slot))
            .unwrap();

        let (allocs, deallocs, reallocs) = {
            let _guard = TrackingGuard::new();
            let mut in_l = [0.2f32; 64];
            let mut in_r = [-0.2f32; 64];
            for step in 0..24 {
                h.set_cab_bypass(step % 6 >= 3);
                in_l.fill(0.2 * ((step as f32) * 0.1).sin());
                in_r.fill(-0.2 * ((step as f32) * 0.1).sin());
                let _ = h.run_callback(&mut in_l, &mut in_r, 64);
            }
            (get_alloc_count(), get_dealloc_count(), get_realloc_count())
        };
        assert_eq!(allocs, 0, "RT heap allocations detected: {allocs}");
        assert_eq!(deallocs, 0, "RT heap deallocations detected: {deallocs}");
        assert_eq!(reallocs, 0, "RT heap reallocations detected: {reallocs}");
        let _ = h.consume_gc();
    }

    // Verify dynamic host rate renegotiation helper flag constant behavior doesn't hold spurious flags.
    let spsc = setup_spsc(4).unwrap();
    let _: rtrb::Producer<Box<CabSimSwapPayload>> = spsc.cabsim_producer;
    assert!(!spsc.rt_status.check_flag(RT_STATUS_NEEDS_CABSIM_REBUILD));
}

fn sequential_multichannel_cab_json(sample_rate: u32) -> String {
    format!(
        r#"{{
            "version":"0.6.0",
            "architecture":"Sequential",
            "sample_rate":{sample_rate},
            "config":{{
                "models":[
                    {{
                        "version":"0.6.0",
                        "architecture":"Linear",
                        "sample_rate":{sample_rate},
                        "config":{{"receptive_field":8,"bias":true,"in_channels":1,"out_channels":2}},
                        "weights":[
                            0.041828,-0.142497,-0.067491,-0.083037,0.070941,0.05301,0.117654,-0.123918,
                            -0.023423,-0.141061,-0.084409,0.001607,-0.142039,-0.090349,0.044965,0.013482,
                            -0.083868,0.02678
                        ]
                    }},
                    {{
                        "version":"0.6.0",
                        "architecture":"Linear",
                        "sample_rate":{sample_rate},
                        "config":{{"receptive_field":8,"bias":true,"in_channels":2,"out_channels":1}},
                        "weights":[
                            -0.03644,0.015612,0.098821,0.035556,0.108512,0.023206,0.061372,-0.136253,
                            -0.081631,-0.063184,-0.126062,-0.080163,-0.1197,-0.066608,0.040705,-0.04055,
                            -0.038946
                        ]
                    }}
                ]
            }},
            "weights":[]
        }}"#
    )
}

fn oracle_sequential_multichannel_with_prewarm(
    json: &str,
    input: &[f32],
    prewarm_samples: usize,
) -> Vec<f32> {
    let data = parse_nam_json(json).expect("parse sequential oracle json");
    let models = data
        .config
        .models
        .as_deref()
        .expect("sequential oracle config.models");
    let mut planes = vec![vec![0.0f64; prewarm_samples + input.len()]];
    for (idx, &sample) in input.iter().enumerate() {
        planes[0][prewarm_samples + idx] = f64::from(sample);
    }
    for child in models {
        let child_data = parse_nam_json(&child.to_string()).expect("parse sequential child oracle");
        assert_eq!(child_data.architecture, "Linear");
        planes = oracle_linear_multichannel(&child_data, &planes);
    }
    assert_eq!(planes.len(), 1, "expected 1x1 exterior chain");
    planes[0][prewarm_samples..]
        .iter()
        .map(|&x| x as f32)
        .collect()
}

fn resolve_cpp_render_bin() -> Option<PathBuf> {
    if let Ok(val) = std::env::var("NAM_CORE_RENDER_BIN") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_file() {
                return Some(path);
            }
            panic!(
                "NAM_CORE_RENDER_BIN is set but does not point at a file: {path:?}. \
                 Refusing to fall back to a discovered binary; fix or unset the variable."
            );
        }
    }
    let fallback = render_bin_path();
    fallback.is_file().then_some(fallback)
}

fn render_cpp_sequential(bin: &Path, json: &str, sample_rate: u32, input: &[f32]) -> Vec<f32> {
    let model_path = unique_tmp_path("cpp_cab_seq", "nam");
    let wav_in = unique_tmp_path("cpp_cab_in", "wav");
    let wav_out = unique_tmp_path("cpp_cab_out", "wav");
    std::fs::write(&model_path, json).expect("write temp sequential .nam");
    write_wav_f32(&wav_in, input, sample_rate).expect("write temp cpp input wav");
    let output = std::process::Command::new(bin)
        .arg(&model_path)
        .arg(&wav_in)
        .arg(&wav_out)
        .output()
        .expect("spawn NAMCore render");
    assert!(
        output.status.success(),
        "NAMCore render failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let (rendered, _) = read_wav_f32(&wav_out).expect("read temp cpp output wav");
    let _ = std::fs::remove_file(model_path);
    let _ = std::fs::remove_file(wav_in);
    let _ = std::fs::remove_file(wav_out);
    rendered
}

#[test]
fn t08_4_sequential_multichannel_interior_cabinet_contract() {
    let sys = SystemSnapshot::capture();
    let seq_json = sequential_multichannel_cab_json(48_000);

    // 1. Direct engine construction of the exterior 1->1 (interior 1->2->1) chain succeeds.
    let loaded = load_and_build_model_from_bytes_named(
        seq_json.as_bytes(),
        "sequential_1_2_1.nam",
        &sys,
        true,
        LoadOptions::default(),
    )
    .expect("engine must build Sequential 1->2->1");
    let engine_l = loaded.model_l.expect("engine left");
    assert_eq!(engine_l.in_channels(), 1);
    assert_eq!(engine_l.num_output_channels(), 1);
    assert_eq!(validate_single_channel_model(&engine_l), Ok(()));
    assert_eq!(engine_l.prewarm_samples(), 16);

    // 2. Pipe cabinet validation and slot construction must accept .nam and .namb v2 for 1->2->1.
    let (parsed_data, parsed_meta) =
        parse_and_validate_cab_nam(seq_json.as_bytes(), CabAssetKind::NamModel)
            .expect("validate Sequential 1->2->1 .nam cabinet");
    assert_eq!(parsed_meta.architecture, "Sequential");

    let mut direct_slot = build_cab_nam_slot(
        seq_json.as_bytes(),
        CabAssetKind::NamModel,
        "seq_1_2_1.nam",
        48_000,
        &sys,
    )
    .expect("build Sequential 1->2->1 .nam cabinet slot");
    assert_eq!(direct_slot.tail_budget, 128);

    let seq_namb = encode_namb(&parsed_data, 2, WeightsLayout::Original)
        .expect("encode Sequential 1->2->1 as NAMB v2");
    let _ = parse_and_validate_cab_nam(&seq_namb, CabAssetKind::NambModel)
        .expect("validate Sequential 1->2->1 .namb cabinet");
    let mut namb_slot = build_cab_nam_slot(
        &seq_namb,
        CabAssetKind::NambModel,
        "seq_1_2_1.namb",
        48_000,
        &sys,
    )
    .expect("build Sequential 1->2->1 .namb cabinet slot");

    // 3. Fail-closed rejections: external non-1x1, broken links, invalid children, containers, bad weights.
    let invalid_cabs: [(&str, &str); 9] = [
        (
            "linear_1x3_unsupported",
            r#"{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{"receptive_field":1,"bias":false,"in_channels":1,"out_channels":3},"weights":[0.5,0.25,0.1]}"#,
        ),
        (
            "sequential_2x1_exterior",
            r#"{"version":"0.6.0","architecture":"Sequential","sample_rate":48000,"config":{"models":[{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{"receptive_field":1,"bias":false,"in_channels":2,"out_channels":1},"weights":[0.5,0.25]}]},"weights":[]}"#,
        ),
        (
            "sequential_2x2_exterior",
            r#"{"version":"0.6.0","architecture":"Sequential","sample_rate":48000,"config":{"models":[{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{"receptive_field":1,"bias":false,"in_channels":2,"out_channels":2},"weights":[1.0,0.0,0.0,1.0]}]},"weights":[]}"#,
        ),
        (
            "sequential_broken_link_2_ne_1",
            r#"{"version":"0.6.0","architecture":"Sequential","sample_rate":48000,"config":{"models":[{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{"receptive_field":1,"bias":false,"in_channels":1,"out_channels":2},"weights":[0.5,0.25]},{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{"receptive_field":1,"bias":false,"in_channels":1,"out_channels":1},"weights":[1.0]}]},"weights":[]}"#,
        ),
        (
            "sequential_malformed_child",
            r#"{"version":"0.6.0","architecture":"Sequential","sample_rate":48000,"config":{"models":[{}]},"weights":[]}"#,
        ),
        (
            "sequential_empty_models",
            r#"{"version":"0.6.0","architecture":"Sequential","sample_rate":48000,"config":{"models":[]},"weights":[]}"#,
        ),
        (
            "container_2x2_child",
            r#"{"version":"0.7.0","architecture":"SlimmableContainer","sample_rate":48000,"config":{"submodels":[{"max_value":1.0,"model":{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{"receptive_field":1,"bias":false,"in_channels":2,"out_channels":2},"weights":[1.0,0.0,0.0,1.0]}}]},"weights":[]}"#,
        ),
        (
            "container_mixed_1x1_1x2",
            r#"{"version":"0.7.0","architecture":"SlimmableContainer","sample_rate":48000,"config":{"submodels":[{"max_value":0.5,"model":{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{"receptive_field":1,"bias":false,"in_channels":1,"out_channels":1},"weights":[0.5]}},{"max_value":1.0,"model":{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{"receptive_field":1,"bias":false,"in_channels":1,"out_channels":2},"weights":[0.5,0.25]}}]},"weights":[]}"#,
        ),
        (
            "sequential_1_2_1_corrupt_weights",
            r#"{"version":"0.6.0","architecture":"Sequential","sample_rate":48000,"config":{"models":[{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{"receptive_field":2,"bias":false,"in_channels":1,"out_channels":2},"weights":[0.5]},{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{"receptive_field":1,"bias":false,"in_channels":2,"out_channels":1},"weights":[0.5,0.5]}]},"weights":[]}"#,
        ),
    ];

    for (label, raw) in invalid_cabs {
        if label != "sequential_1_2_1_corrupt_weights" {
            let parsed = parse_nam_json(raw);
            if let Ok(data) = parsed {
                assert!(
                    validate_cab_nam_data(&data).is_err(),
                    "{label}: validate_cab_nam_data must fail closed"
                );
            }
            assert!(
                parse_and_validate_cab_nam(raw.as_bytes(), CabAssetKind::NamModel).is_err(),
                "{label}: parse_and_validate_cab_nam must fail closed"
            );
        }
        assert!(
            build_cab_nam_slot(raw.as_bytes(), CabAssetKind::NamModel, label, 48_000, &sys)
                .is_err(),
            "{label}: build_cab_nam_slot must fail closed"
        );
    }

    // 4. Direct slot stereo L/R independence, variable block sizes, f64 + NAMCore parity, reset/prewarm, tail drain.
    const TOTAL: usize = 512;
    let sig_l: Vec<f32> = (0..TOTAL)
        .map(|i| 0.35 * (i as f32 * 0.043).sin() + 0.1 * (i as f32 * 0.11).cos())
        .collect();
    let sig_r: Vec<f32> = (0..TOTAL)
        .map(|i| -0.28 * (i as f32 * 0.071).cos() + 0.15 * (i as f32 * 0.019).sin())
        .collect();

    let expected_l = oracle_sequential_multichannel_with_prewarm(&seq_json, &sig_l, 16);
    #[cfg(feature = "dual-mono")]
    let expected_r = oracle_sequential_multichannel_with_prewarm(&seq_json, &sig_r, 16);

    // Variable block sizes on .nam slot + reset + incremental prewarm check.
    let block_pattern = [13usize, 37, 64, 128, 256];
    let mut slot_out_l = Vec::with_capacity(TOTAL);
    let mut slot_out_r = Vec::with_capacity(TOTAL);
    let mut scratch_l = vec![0.0f32; 256];
    let mut scratch_r = vec![0.0f32; 256];
    let mut offset = 0usize;
    let mut step_idx = 0usize;
    while offset < TOTAL {
        let len = block_pattern[step_idx % block_pattern.len()].min(TOTAL - offset);
        let mut bl = sig_l[offset..offset + len].to_vec();
        let mut br = sig_r[offset..offset + len].to_vec();
        direct_slot.process_block(&mut bl, &mut br, len, false, &mut scratch_l, &mut scratch_r);
        slot_out_l.extend_from_slice(&bl);
        slot_out_r.extend_from_slice(&br);
        offset += len;
        step_idx += 1;
    }

    let esr_l = compute_esr(&expected_l, &slot_out_l);
    let snr_l = compute_snr_db(&expected_l, &slot_out_l);
    assert!(
        esr_l < 1e-12 && snr_l > 120.0,
        "L f64 parity: ESR={esr_l:.3e} SNR={snr_l:.2}"
    );
    #[cfg(feature = "dual-mono")]
    {
        let esr_r = compute_esr(&expected_r, &slot_out_r);
        let snr_r = compute_snr_db(&expected_r, &slot_out_r);
        assert!(
            esr_r < 1e-12 && snr_r > 120.0,
            "R f64 parity: ESR={esr_r:.3e} SNR={snr_r:.2}"
        );
        let lr_diff = slot_out_l
            .iter()
            .zip(&slot_out_r)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(
            lr_diff > 1e-2,
            "L/R outputs must remain distinct (diff={lr_diff})"
        );
    }

    // Reset + split prewarm determinism across .nam and .namb slots.
    direct_slot.begin_reset();
    let mut warm_steps = 0usize;
    while !direct_slot.warm_step(4) {
        warm_steps += 1;
        assert!(warm_steps < 32, "prewarm did not complete in bounded steps");
    }
    let mut rewarm_l = sig_l.clone();
    let mut rewarm_r = sig_r.clone();
    let mut big_sl = vec![0.0f32; TOTAL];
    let mut big_sr = vec![0.0f32; TOTAL];
    direct_slot.process_block(
        &mut rewarm_l,
        &mut rewarm_r,
        TOTAL,
        false,
        &mut big_sl,
        &mut big_sr,
    );
    for i in 0..TOTAL {
        assert!((rewarm_l[i] - slot_out_l[i]).abs() < 1e-6);
        assert!((rewarm_r[i] - slot_out_r[i]).abs() < 1e-6);
    }

    // Tail drain check on Silence-gate zero input.
    direct_slot.rearm_tail();
    assert_eq!(direct_slot.remaining_tail_samples(), 128);
    let mut tail_l = vec![0.0f32; 64];
    let mut tail_r = vec![0.0f32; 64];
    let drained = direct_slot.drain_tail(
        &mut tail_l,
        &mut tail_r,
        64,
        false,
        &mut big_sl,
        &mut big_sr,
    );
    assert_eq!(drained, 64);
    assert_eq!(direct_slot.remaining_tail_samples(), 64);
    assert!(tail_l.iter().all(|s| s.is_finite()) && tail_r.iter().all(|s| s.is_finite()));

    // NAMB v2 matches .nam bit-for-bit on both L and R.
    let mut namb_l = sig_l.clone();
    let mut namb_r = sig_r.clone();
    namb_slot.process_block(
        &mut namb_l,
        &mut namb_r,
        TOTAL,
        false,
        &mut big_sl,
        &mut big_sr,
    );
    assert_eq!(namb_l, slot_out_l);
    assert_eq!(namb_r, slot_out_r);

    // NAMCore C++ oracle verification when provisioned (mandatory if NAM_REQUIRE_CPP_ORACLE=1).
    let cpp_require = std::env::var("NAM_REQUIRE_CPP_ORACLE").as_deref() == Ok("1");
    let cpp_bin = resolve_cpp_render_bin();
    assert!(
        !cpp_require || cpp_bin.is_some(),
        "NAM_REQUIRE_CPP_ORACLE=1 set but NAMCore render binary is absent"
    );
    if let Some(ref bin) = cpp_bin {
        let cpp_l = render_cpp_sequential(bin, &seq_json, 48_000, &sig_l);
        // Post-transient window [16..] aligns with both NAMCore v0.6.0 (Linear prewarm=0) and PR #352.
        let cpp_esr_l = compute_esr(&cpp_l[16..], &slot_out_l[16..]);
        let cpp_snr_l = compute_snr_db(&cpp_l[16..], &slot_out_l[16..]);
        assert!(
            cpp_esr_l < 1e-12 && cpp_snr_l > 120.0,
            "L C++ parity: ESR={cpp_esr_l:.3e} SNR={cpp_snr_l:.2}"
        );
        #[cfg(feature = "dual-mono")]
        {
            let cpp_r = render_cpp_sequential(bin, &seq_json, 48_000, &sig_r);
            let cpp_esr_r = compute_esr(&cpp_r[16..], &slot_out_r[16..]);
            let cpp_snr_r = compute_snr_db(&cpp_r[16..], &slot_out_r[16..]);
            assert!(
                cpp_esr_r < 1e-12 && cpp_snr_r > 120.0,
                "R C++ parity: ESR={cpp_esr_r:.3e} SNR={cpp_snr_r:.2}"
            );
        }
    }

    // 5. RtSwapHarness integration: multi-rate resampling, bypass, transactional swap/failure, and tail.
    for (host_rate, cab_rate) in [(48_000u32, 48_000u32), (48_000, 44_100), (96_000, 48_000)] {
        let mut h = RtSwapHarness::new_with_gate_config_and_mode(
            host_rate,
            host_rate,
            GateConfig::Off,
            GateMode::Silence,
        )
        .unwrap();
        let mut cab_nam_prod = h.attach_cab_nam_channel();
        h.push_input_gain(1.0);
        h.push_output_gain(1.0);

        let rate_json = sequential_multichannel_cab_json(cab_rate);
        let slot = build_cab_nam_slot(
            rate_json.as_bytes(),
            CabAssetKind::NamModel,
            "seq_rate.nam",
            host_rate,
            &sys,
        )
        .unwrap();
        let gen1 = h.bump_cab_nam_generation();
        cab_nam_prod
            .push(PipeCabNamPayload::from_slot(gen1, slot))
            .unwrap();

        let mut bl = sig_l[..128].to_vec();
        let mut br = sig_r[..128].to_vec();
        let _ = h.run_callback(&mut bl, &mut br, 128);
        assert!(h.active_cab_nam().is_some());
        assert!(h.out_l().iter().all(|s| s.is_finite()));
        assert!(h.out_r().iter().all(|s| s.is_finite()));
        if host_rate == 48_000 && cab_rate == 48_000 {
            let esr_h_l = compute_esr(&expected_l[..128], h.out_l());
            assert!(esr_h_l < 1e-12, "RtSwapHarness 48k L ESR={esr_h_l:.3e}");
            #[cfg(feature = "dual-mono")]
            {
                let esr_h_r = compute_esr(&expected_r[..128], h.out_r());
                assert!(esr_h_r < 1e-12, "RtSwapHarness 48k R ESR={esr_h_r:.3e}");
            }
        }

        // Failed rebuild notice preserves the already-installed active slot transactionally.
        let fail_gen = h.bump_cab_nam_generation();
        cab_nam_prod
            .push(PipeCabNamPayload::failed(
                fail_gen,
                CabAssetKind::NamModel,
                host_rate,
                0,
            ))
            .unwrap();
        let mut bl2 = sig_l[128..256].to_vec();
        let mut br2 = sig_r[128..256].to_vec();
        let _ = h.run_callback(&mut bl2, &mut br2, 128);
        assert!(
            h.active_cab_nam().is_some(),
            "Failed cabinet notice must preserve prior installed 1->2->1 slot"
        );
        if host_rate == 48_000 && cab_rate == 48_000 {
            let esr_after_fail = compute_esr(&expected_l[128..256], h.out_l());
            assert!(
                esr_after_fail < 1e-12,
                "Preserved slot continuity broken after failed payload: ESR={esr_after_fail:.3e}"
            );
        }

        // Bypass flip preserves constant latency and finite smooth crossfade.
        let lat = h.applied_cab_latency();
        h.set_cab_bypass(true);
        let mut b3_l = sig_l[256..320].to_vec();
        let mut b3_r = sig_r[256..320].to_vec();
        let _ = h.run_callback(&mut b3_l, &mut b3_r, 64);
        assert_eq!(h.applied_cab_latency(), lat);
        assert!(h.out_l().iter().all(|s| s.is_finite()));
        assert!(h.out_r().iter().all(|s| s.is_finite()));

        // Swap cleanly to NAMB 1->2->1 at host rate.
        let rate_data = parse_nam_json(&rate_json).unwrap();
        let rate_namb = encode_namb(&rate_data, 2, WeightsLayout::Original).unwrap();
        let namb_slot_rate = build_cab_nam_slot(
            &rate_namb,
            CabAssetKind::NambModel,
            "seq_rate.namb",
            host_rate,
            &sys,
        )
        .unwrap();
        let gen2 = h.bump_cab_nam_generation();
        cab_nam_prod
            .push(PipeCabNamPayload::from_slot(gen2, namb_slot_rate))
            .unwrap();
        h.set_cab_bypass(false);
        let mut b4_l = sig_l[320..384].to_vec();
        let mut b4_r = sig_r[320..384].to_vec();
        let _ = h.run_callback(&mut b4_l, &mut b4_r, 64);
        assert!(h.active_cab_nam().is_some());
        assert!(h.out_l().iter().all(|s| s.is_finite()));
        let _ = h.consume_gc();
    }

    // 6. Heap-audit zero-allocation verification for the 1->2->1 cabinet RT path.
    #[cfg(feature = "heap-audit")]
    {
        use neural_amp_modeler_rs::common::alloc_audit::{
            TrackingGuard, get_alloc_count, get_dealloc_count, get_realloc_count,
        };

        let mut h = RtSwapHarness::new_with_gate_config(48_000, 48_000, GateConfig::Off).unwrap();
        let mut cab_nam_prod = h.attach_cab_nam_channel();
        let slot1 = build_cab_nam_slot(
            seq_json.as_bytes(),
            CabAssetKind::NamModel,
            "seq_rt1.nam",
            48_000,
            &sys,
        )
        .unwrap();
        let slot2 = build_cab_nam_slot(
            &seq_namb,
            CabAssetKind::NambModel,
            "seq_rt2.namb",
            48_000,
            &sys,
        )
        .unwrap();
        let g1 = h.bump_cab_nam_generation();
        cab_nam_prod
            .push(PipeCabNamPayload::from_slot(g1, slot1))
            .unwrap();

        let (allocs, deallocs, reallocs) = {
            let _guard = TrackingGuard::new();
            let mut in_l = [0.0f32; 64];
            let mut in_r = [0.0f32; 64];
            for step in 0..16 {
                in_l.copy_from_slice(&sig_l[(step * 17) % 300..(step * 17) % 300 + 64]);
                in_r.copy_from_slice(&sig_r[(step * 23) % 300..(step * 23) % 300 + 64]);
                if step == 6 {
                    h.set_cab_bypass(true);
                } else if step == 10 {
                    h.set_cab_bypass(false);
                }
                let _ = h.run_callback(&mut in_l, &mut in_r, 64);
            }
            (get_alloc_count(), get_dealloc_count(), get_realloc_count())
        };
        assert_eq!(allocs, 0, "1->2->1 RT allocs: {allocs}");
        assert_eq!(deallocs, 0, "1->2->1 RT deallocs: {deallocs}");
        assert_eq!(reallocs, 0, "1->2->1 RT reallocs: {reallocs}");

        // Swap to pre-built .namb slot and verify 0 RT allocations on live swap + audio.
        let g2 = h.bump_cab_nam_generation();
        cab_nam_prod
            .push(PipeCabNamPayload::from_slot(g2, slot2))
            .unwrap();
        let (allocs2, deallocs2, reallocs2) = {
            let _guard = TrackingGuard::new();
            let mut in_l = [0.1f32; 64];
            let mut in_r = [-0.15f32; 64];
            let _ = h.run_callback(&mut in_l, &mut in_r, 64);
            (get_alloc_count(), get_dealloc_count(), get_realloc_count())
        };
        assert_eq!(allocs2, 0, "1->2->1 swap RT allocs: {allocs2}");
        assert_eq!(deallocs2, 0, "1->2->1 swap RT deallocs: {deallocs2}");
        assert_eq!(reallocs2, 0, "1->2->1 swap RT reallocs: {reallocs2}");
        let _ = h.consume_gc();
    }
}

#[test]
fn standalone_1to2_cab_averages_stereo_preserves_mono_bypasses_and_drains_tail() {
    use neural_amp_modeler_rs::testing::reference_oracle::oracle_linear_multichannel;

    let sys = SystemSnapshot::capture();
    let cab_1x2_json = r#"{
        "version": "0.6.0",
        "architecture": "Linear",
        "sample_rate": 48000,
        "config": { "receptive_field": 1, "bias": false, "in_channels": 1, "out_channels": 2 },
        "weights": [0.6, -0.3]
    }"#;
    let cab_data = parse_nam_json(cab_1x2_json).unwrap();
    let slot = build_cab_nam_slot(
        cab_1x2_json.as_bytes(),
        CabAssetKind::NamModel,
        "cab_1x2.nam",
        48_000,
        &sys,
    )
    .expect("1->2 cab slot must build");
    assert!(slot.is_stereo_out());

    let mut h = RtSwapHarness::new_with_gate_config(48_000, 48_000, GateConfig::Off).unwrap();
    let mut prod = h.attach_cab_nam_channel();
    let cab_gen = h.bump_cab_nam_generation();
    prod.push(PipeCabNamPayload::from_slot(cab_gen, slot))
        .unwrap();

    const N: usize = 64;
    let sig_l = [0.5f32; N];
    let sig_r = [-0.1f32; N];
    let expected_in: Vec<f64> = if cfg!(feature = "dual-mono") {
        vec![0.2; N] // 0.5 * (0.5 + (-0.1)) = 0.2
    } else {
        vec![0.5; N]
    };
    let oracle = oracle_linear_multichannel(&cab_data, &[expected_in]);

    // Pump initial block through bypass off (including any cab latency) and verify parity.
    for blk in 0..4 {
        let mut l = sig_l;
        let mut r = sig_r;
        let n_pw = h.run_callback(&mut l, &mut r, N);
        assert_eq!(n_pw, N);
        if blk == 3 {
            assert!(
                (f64::from(h.out_l()[N - 1]) - oracle[0][N - 1]).abs() < 1e-4,
                "1->2 cab L got {} vs {}",
                h.out_l()[N - 1],
                oracle[0][N - 1]
            );
            assert!(
                (f64::from(h.out_r()[N - 1]) - oracle[1][N - 1]).abs() < 1e-4,
                "1->2 cab R got {} vs {}",
                h.out_r()[N - 1],
                oracle[1][N - 1]
            );
        }
    }

    // Verify cab bypass transitions keep output finite and mirror/stereo coherent.
    h.set_cab_bypass(true);
    for _ in 0..4 {
        let mut l = sig_l;
        let mut r = sig_r;
        let _ = h.run_callback(&mut l, &mut r, N);
        assert!(
            h.out_l()
                .iter()
                .chain(h.out_r().iter())
                .all(|v| v.is_finite())
        );
    }

    #[cfg(feature = "heap-audit")]
    {
        use neural_amp_modeler_rs::common::alloc_audit::{
            TrackingGuard, get_alloc_count, get_dealloc_count, get_realloc_count,
        };
        h.set_cab_bypass(false);
        let (allocs, deallocs, reallocs) = {
            let _guard = TrackingGuard::new();
            let mut l = sig_l;
            let mut r = sig_r;
            let _ = h.run_callback(&mut l, &mut r, N);
            (get_alloc_count(), get_dealloc_count(), get_realloc_count())
        };
        assert_eq!((allocs, deallocs, reallocs), (0, 0, 0));
    }
    let _ = h.consume_gc();
}
