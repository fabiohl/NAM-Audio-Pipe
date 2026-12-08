// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Unit tests for standalone initialization: SPSC communication channel setup,
//! initial model/cabsim loading behaviors, error hints, and partition clamping.

use super::*;

#[test]
fn test_setup_communication_channels() {
    let channels = setup_communication_channels().expect("test SPSC setup");
    assert!(channels.param_consumer.slots() <= spsc::SPSC_CAPACITY);
}

#[test]
fn test_load_initial_model_none() {
    let _guard = GLOBAL_MODEL_STATE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut channels = setup_communication_channels().expect("test SPSC setup");
    let sys = SystemSnapshot::capture();
    let result = load_initial_model(
        None,
        &sys,
        crate::standalone::calibration::CalibrationConfig::default(),
        false,
        false,
        &mut channels.param_producer,
    );
    assert!(result.full_wavenet_model_l.is_none());
    assert!(result.full_wavenet_model_r.is_none());
    assert!(result.architecture.is_empty());
}

#[test]
fn test_load_initial_cabsim_none() {
    let mut channels = setup_communication_channels().expect("test SPSC setup");
    let result = load_initial_cabsim(
        None,
        128,
        false,
        Default::default(),
        &mut channels.cabsim_producer,
    )
    .unwrap();
    assert!(result.is_none());
}

// An explicitly requested IR that cannot be loaded is fatal by
// default (same contract as `--model`); `--cab-optional` restores the
// graceful `Ok(None)` path.
#[test]
fn load_initial_cabsim_missing_path_is_fatal_by_default() {
    let mut channels = setup_communication_channels().expect("test SPSC setup");
    let missing = std::path::Path::new("/nonexistent/definitely/missing_ir.wav");
    let err = load_initial_cabsim(
        Some(missing),
        128,
        false,
        Default::default(),
        &mut channels.cabsim_producer,
    )
    .err()
    .expect("a missing --cab must be fatal by default");
    assert!(
        err.to_string().contains("Cab-sim IR load failed"),
        "fatal error must name the failure, got: {err}"
    );
}

#[test]
fn load_initial_cabsim_missing_path_is_optional_with_flag() {
    let mut channels = setup_communication_channels().expect("test SPSC setup");
    let missing = std::path::Path::new("/nonexistent/definitely/missing_ir.wav");
    let result = load_initial_cabsim(
        Some(missing),
        128,
        true,
        Default::default(),
        &mut channels.cabsim_producer,
    )
    .expect("--cab-optional must keep going without the IR");
    assert!(result.is_none());
}

#[test]
fn model_load_hint_is_specific_per_root_cause() {
    use neural_amp_modeler_rs::common::diagnostics::NamErrorCode;
    use neural_amp_modeler_rs::loader::{JsonError, LoadError};
    // Unsupported version → re-export/upgrade hint.
    let version = LoadError::Json(JsonError::UnsupportedVersion {
        raw: "9.9.9".to_string(),
        reason: "future schema".to_string(),
    });
    assert!(model_load_hint(&version).contains("newer NAM version"));
    // Unknown activation → activation/re-export hint.
    let unknown_act = LoadError::InvalidTopology {
        code: NamErrorCode::NamJsonUnknownActivation,
        reason: "unknown activation 'Swish'".to_string(),
    };
    assert!(model_load_hint(&unknown_act).contains("activation"));
    // Invalid model topology → topology/version hint.
    let bad_topo = LoadError::InvalidTopology {
        code: NamErrorCode::InvalidModelTopology,
        reason: "gating_mode invalid".to_string(),
    };
    assert!(model_load_hint(&bad_topo).contains("topology"));
    // Sample rate mismatch → host sample rate hint.
    let bad_rate = LoadError::InvalidTopology {
        code: NamErrorCode::NamJsonSampleRateMismatch,
        reason: "non-positive sample rate".to_string(),
    };
    assert!(model_load_hint(&bad_rate).contains("sample rate"));
    // Sequential/container children with conflicting rates (E1309) → its own hint,
    // not the generic fallback and not the E1315 wording.
    let bad_seq_rate = LoadError::InvalidTopology {
        code: NamErrorCode::SequentialSampleRateMismatch,
        reason: "effective sample rate resolution failed".to_string(),
    };
    let hint = model_load_hint(&bad_seq_rate);
    assert!(hint.contains("conflicting sample rates"));
    assert!(!hint.contains("parent model sample rate"));
    // Unsupported architecture → update/architecture hint.
    let arch = LoadError::UnsupportedArchitecture("SomeFutureNet".to_string());
    assert!(model_load_hint(&arch).contains("architecture"));
    // Read failures → permissions/path hint.
    let io = LoadError::Io(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
    assert!(model_load_hint(&io).contains("permissions"));
}

#[test]
fn initial_cabsim_partition_size_follows_policy_and_clamps_domain() {
    // The policy set {32, 64, 128, 256} maps identically — the latency is
    // exactly the chosen partition, never derived from the quantum.
    assert_eq!(initial_cabsim_partition_size(32), 32);
    assert_eq!(initial_cabsim_partition_size(64), 64);
    assert_eq!(initial_cabsim_partition_size(128), 128);
    assert_eq!(initial_cabsim_partition_size(256), 256);
    // Defense-in-depth clamp (the CLI already rejects out-of-set values):
    // the partition can never leave the engine's safe domain.
    assert_eq!(initial_cabsim_partition_size(0), 16);
    assert_eq!(initial_cabsim_partition_size(1), 16);
    assert_eq!(initial_cabsim_partition_size(16384), MAX_RESAMP_BUF);
    assert_eq!(initial_cabsim_partition_size(u32::MAX), MAX_RESAMP_BUF);
}

static GLOBAL_MODEL_STATE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(feature = "testing")]
#[test]
fn amp_geometry_setup_and_callback_containment() {
    use crate::standalone::calibration::CalibrationConfig;
    use crate::standalone::pw_host::RtSwapHarness;
    use neural_amp_modeler_rs::common::spsc::ParamPayload;
    use neural_amp_modeler_rs::loader::nam_json::{WeightsLayout, parse_nam_json};
    use neural_amp_modeler_rs::loader::namb_encoder::encode_namb;
    use std::sync::atomic::AtomicU32;

    static TMP_SEQ: AtomicU32 = AtomicU32::new(0);
    let _guard = GLOBAL_MODEL_STATE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let sys = SystemSnapshot::capture();

    let lin_1x1_json = r#"{
        "version": "0.6.0",
        "architecture": "Linear",
        "sample_rate": 48000,
        "config": { "receptive_field": 2, "bias": true, "in_channels": 1, "out_channels": 1 },
        "weights": [2.0, 0.5, 0.1]
    }"#;
    let seq_1x1_json = r#"{
        "version": "0.6.0",
        "architecture": "Sequential",
        "sample_rate": 48000,
        "config": {
            "models": [
                {
                    "version": "0.6.0",
                    "architecture": "Linear",
                    "sample_rate": 48000,
                    "config": { "receptive_field": 1, "bias": true, "in_channels": 1, "out_channels": 2 },
                    "weights": [2.0, -1.0, 0.05, -0.05]
                },
                {
                    "version": "0.6.0",
                    "architecture": "Linear",
                    "sample_rate": 48000,
                    "config": { "receptive_field": 1, "bias": true, "in_channels": 2, "out_channels": 1 },
                    "weights": [0.5, 0.25, 0.1]
                }
            ]
        },
        "weights": []
    }"#;
    let lin_1x2_json = r#"{
        "version": "0.6.0",
        "architecture": "Linear",
        "sample_rate": 48000,
        "config": { "receptive_field": 2, "bias": true, "in_channels": 1, "out_channels": 2 },
        "weights": [2.0, 0.0, -3.0, 0.0, 0.1, -0.2]
    }"#;
    let lin_2x1_json = r#"{
        "version": "0.6.0",
        "architecture": "Linear",
        "sample_rate": 48000,
        "config": { "receptive_field": 1, "bias": true, "in_channels": 2, "out_channels": 1 },
        "weights": [1.5, -0.5, 0.05]
    }"#;
    let lin_2x2_json = r#"{
        "version": "0.6.0",
        "architecture": "Linear",
        "sample_rate": 48000,
        "config": { "receptive_field": 1, "bias": true, "in_channels": 2, "out_channels": 2 },
        "weights": [2.0, 0.15]
    }"#;
    let seq_1x2_json = r#"{
        "version": "0.6.0",
        "architecture": "Sequential",
        "sample_rate": 48000,
        "config": {
            "models": [
                {
                    "version": "0.6.0",
                    "architecture": "Linear",
                    "sample_rate": 48000,
                    "config": { "receptive_field": 1, "bias": true, "in_channels": 1, "out_channels": 1 },
                    "weights": [2.0, 0.0]
                },
                {
                    "version": "0.6.0",
                    "architecture": "Linear",
                    "sample_rate": 48000,
                    "config": { "receptive_field": 1, "bias": true, "in_channels": 1, "out_channels": 2 },
                    "weights": [1.0, -1.5, 0.25, -0.5]
                }
            ]
        },
        "weights": []
    }"#;
    let seq_2x1_json = r#"{
        "version": "0.6.0",
        "architecture": "Sequential",
        "sample_rate": 48000,
        "config": {
            "models": [
                {
                    "version": "0.6.0",
                    "architecture": "Linear",
                    "sample_rate": 48000,
                    "config": { "receptive_field": 1, "bias": true, "in_channels": 2, "out_channels": 1 },
                    "weights": [1.0, -0.5, 0.0]
                },
                {
                    "version": "0.6.0",
                    "architecture": "Linear",
                    "sample_rate": 48000,
                    "config": { "receptive_field": 1, "bias": true, "in_channels": 1, "out_channels": 1 },
                    "weights": [2.0, 0.1]
                }
            ]
        },
        "weights": []
    }"#;
    let seq_2x2_json = r#"{
        "version": "0.6.0",
        "architecture": "Sequential",
        "sample_rate": 48000,
        "config": {
            "models": [
                {
                    "version": "0.6.0",
                    "architecture": "Linear",
                    "sample_rate": 48000,
                    "config": { "receptive_field": 1, "bias": true, "in_channels": 2, "out_channels": 2 },
                    "weights": [1.0, 0.0]
                },
                {
                    "version": "0.6.0",
                    "architecture": "Linear",
                    "sample_rate": 48000,
                    "config": { "receptive_field": 1, "bias": true, "in_channels": 2, "out_channels": 2 },
                    "weights": [2.0, 0.1]
                }
            ]
        },
        "weights": []
    }"#;

    let cases = [
        ("lin_1x1", lin_1x1_json, true, 1, 1),
        ("seq_1x1_1x2x1", seq_1x1_json, true, 1, 1),
        ("lin_1x2", lin_1x2_json, true, 1, 2),
        ("lin_2x1", lin_2x1_json, false, 2, 1),
        ("lin_2x2", lin_2x2_json, false, 2, 2),
        ("seq_1x2", seq_1x2_json, true, 1, 2),
        ("seq_2x1", seq_2x1_json, false, 2, 1),
        ("seq_2x2", seq_2x2_json, false, 2, 2),
        (
            "lin_1x3",
            r#"{"version":"0.6.0","architecture":"Linear","sample_rate":48000,"config":{"receptive_field":1,"bias":false,"in_channels":1,"out_channels":3},"weights":[1.0,2.0,3.0]}"#,
            false,
            1,
            3,
        ),
    ];

    for (name, json, should_accept, exp_in, exp_out) in cases {
        let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nam_path = std::env::temp_dir().join(format!(
            "nam_pipe_geom_{}_{n}_{name}.nam",
            std::process::id()
        ));
        std::fs::write(&nam_path, json).unwrap();
        let parsed = parse_nam_json(json).unwrap();
        let namb_res = encode_namb(&parsed, 2, WeightsLayout::Original);
        let mut formats: Vec<(&str, std::path::PathBuf)> = vec![("nam", nam_path.clone())];
        if let Ok(namb_bytes) = namb_res {
            let namb_path = std::env::temp_dir().join(format!(
                "nam_pipe_geom_{}_{n}_{name}.namb",
                std::process::id()
            ));
            std::fs::write(&namb_path, &namb_bytes).unwrap();
            formats.push(("namb", namb_path));
        }

        for (fmt, path) in &formats {
            let mut channels = setup_communication_channels().unwrap();

            if should_accept {
                let setup = try_load_initial_model(
                    Some(path.as_path()),
                    &sys,
                    CalibrationConfig::default(),
                    false,
                    false,
                    &mut channels.param_producer,
                )
                .unwrap_or_else(|e| panic!("expected {name} ({fmt}) to load, got {e}"));
                assert!(!setup.architecture.is_empty());

                let ParamPayload::LoadModel {
                    model_l,
                    model_r,
                    input_mult_adj,
                    output_mult_adj,
                    sample_rate,
                } = channels.param_consumer.pop().expect("LoadModel pushed")
                else {
                    panic!("expected LoadModel");
                };
                let ml = model_l.as_ref().expect("model_l");
                assert_eq!(ml.in_channels(), exp_in);
                assert_eq!(ml.num_output_channels(), exp_out);

                let mut harness = RtSwapHarness::new(48_000, sample_rate).unwrap();
                harness.push_load_model(
                    model_l,
                    model_r,
                    input_mult_adj,
                    output_mult_adj,
                    sample_rate,
                );
                for frames in [1usize, 17, 64, 129] {
                    let mut in_l = vec![0.5f32; frames];
                    let mut in_r = vec![-0.25f32; frames];
                    let n_pw = harness.run_callback(&mut in_l, &mut in_r, frames);
                    assert_eq!(n_pw, frames);
                    assert!(harness.out_l()[0].is_finite());
                    assert!(harness.out_r()[0].is_finite());
                }
            } else {
                // Establish active valid 1x1 baseline before attempting invalid load.
                let baseline_path = std::env::temp_dir()
                    .join(format!("nam_pipe_base_{}_{n}.nam", std::process::id()));
                std::fs::write(&baseline_path, lin_1x1_json).unwrap();
                try_load_initial_model(
                    Some(baseline_path.as_path()),
                    &sys,
                    CalibrationConfig::default(),
                    false,
                    false,
                    &mut channels.param_producer,
                )
                .expect("baseline 1x1 load");
                let baseline_name = ACTIVE_MODEL_NAME.read().unwrap().clone();
                let baseline_mem = ACTIVE_MODEL_MEMORY_BYTES.load(Ordering::Relaxed);
                let _ = channels.param_consumer.pop();

                let err = try_load_initial_model(
                    Some(path.as_path()),
                    &sys,
                    CalibrationConfig::default(),
                    false,
                    false,
                    &mut channels.param_producer,
                )
                .err()
                .unwrap_or_else(|| panic!("expected {name} ({fmt}) to fail"));
                let _ = std::fs::remove_file(&baseline_path);

                let expected_tag = format!("{exp_in}-in/{exp_out}-out");
                assert!(
                    err.contains(&expected_tag),
                    "{name} ({fmt}) error must contain {expected_tag}, got: {err}"
                );
                assert!(
                    err.contains("E1305") || err.contains("InvalidModelTopology"),
                    "{name} ({fmt}) error must carry E1305/InvalidModelTopology, got: {err}"
                );
                assert!(
                    channels.param_consumer.pop().is_err(),
                    "rejected {name} ({fmt}) must not push LoadModel to SPSC"
                );
                assert_eq!(
                    *ACTIVE_MODEL_NAME.read().unwrap(),
                    baseline_name,
                    "rejected {name} ({fmt}) must preserve ACTIVE_MODEL_NAME"
                );
                assert_eq!(
                    ACTIVE_MODEL_MEMORY_BYTES.load(Ordering::Relaxed),
                    baseline_mem,
                    "rejected {name} ({fmt}) must preserve ACTIVE_MODEL_MEMORY_BYTES"
                );
            }
        }

        for (_, path) in formats {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(feature = "testing")]
#[test]
fn standalone_1to2_amp_sums_l_plus_r_and_matches_f64_oracle() {
    use crate::standalone::calibration::CalibrationConfig;
    use crate::standalone::cli_domain::GateConfig;
    use crate::standalone::pw_host::RtSwapHarness;
    use neural_amp_modeler_rs::common::spsc::{ParamPayload, RT_STATUS_HOST_CONTRACT_VIOLATION};
    use neural_amp_modeler_rs::loader::nam_json::parse_nam_json;
    use neural_amp_modeler_rs::testing::reference_oracle::oracle_linear_multichannel;

    let _guard = GLOBAL_MODEL_STATE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let sys = SystemSnapshot::capture();

    let lin_1x2 = r#"{
        "version": "0.6.0",
        "architecture": "Linear",
        "sample_rate": 48000,
        "config": { "receptive_field": 1, "bias": true, "in_channels": 1, "out_channels": 2 },
        "weights": [2.0, -3.0, 0.1, -0.2]
    }"#;
    let model_data = parse_nam_json(lin_1x2).unwrap();
    let path = std::env::temp_dir().join(format!("nam_pipe_1x2_app_{}.nam", std::process::id()));
    std::fs::write(&path, lin_1x2).unwrap();

    let mut channels = setup_communication_channels().unwrap();
    try_load_initial_model(
        Some(path.as_path()),
        &sys,
        CalibrationConfig::default(),
        false,
        false,
        &mut channels.param_producer,
    )
    .expect("1->2 standalone load");
    let _ = std::fs::remove_file(&path);

    let ParamPayload::LoadModel {
        model_l,
        model_r,
        input_mult_adj,
        output_mult_adj,
        sample_rate,
    } = channels.param_consumer.pop().unwrap()
    else {
        panic!("expected LoadModel");
    };
    assert!(
        model_r.is_none(),
        "1->2 coupled amp drops redundant model_r"
    );

    let mut harness =
        RtSwapHarness::new_with_gate_config(48_000, sample_rate, GateConfig::Off).expect("harness");
    harness.push_load_model(
        model_l,
        model_r,
        input_mult_adj,
        output_mult_adj,
        sample_rate,
    );

    let frames = 64usize;
    let mut in_l: Vec<f32> = (0..frames)
        .map(|i| 0.35 * ((i as f32) * 0.11).sin())
        .collect();
    let mut in_r: Vec<f32> = (0..frames)
        .map(|i| -0.15 * ((i as f32) * 0.07).cos())
        .collect();
    let expected_mono_in: Vec<f64> = if cfg!(feature = "dual-mono") {
        in_l.iter()
            .zip(in_r.iter())
            .map(|(&l, &r)| f64::from(l) + f64::from(r))
            .collect()
    } else {
        in_l.iter().map(|&l| f64::from(l)).collect()
    };
    let oracle = oracle_linear_multichannel(&model_data, &[expected_mono_in]);

    let n_pw = harness.run_callback(&mut in_l, &mut in_r, frames);
    assert_eq!(n_pw, frames);
    assert!(
        !harness
            .rt_status()
            .check_flag(RT_STATUS_HOST_CONTRACT_VIOLATION)
    );

    for i in 4..frames {
        assert!(
            (f64::from(harness.out_l()[i]) - oracle[0][i]).abs() < 1e-4,
            "Standalone L[{i}] got {} vs APP_API oracle {}",
            harness.out_l()[i],
            oracle[0][i]
        );
        assert!(
            (f64::from(harness.out_r()[i]) - oracle[1][i]).abs() < 1e-4,
            "Standalone R[{i}] got {} vs APP_API oracle {}",
            harness.out_r()[i],
            oracle[1][i]
        );
    }
}
