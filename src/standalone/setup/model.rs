// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use crate::standalone::calibration::{
    CalibrationConfig, ModelCalibrationMeta, resolve_model_calibration,
};
use crate::standalone::colors::Colorize;
use crate::standalone::exit;
use neural_amp_modeler_rs::SystemSnapshot;
use neural_amp_modeler_rs::common::diagnostics::{
    ACTIVE_MODEL_INFO, ACTIVE_MODEL_MEMORY_BYTES, ACTIVE_MODEL_NAME, ACTIVE_SAMPLE_RATE,
};
use neural_amp_modeler_rs::common::spsc::ParamPayload;
use neural_amp_modeler_rs::loader;
use neural_amp_modeler_rs::loader::nam_json::NamModelData;
use neural_amp_modeler_rs::loader::validate_host_model_geometry;
use neural_amp_modeler_rs::models::slimmable::clone_wavenet_for_slimmable_storage;
use neural_amp_modeler_rs::models::{NamModel, StaticModel};
use rtrb::Producer;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Result of loading the initial neural model.
pub struct InitialModelSetup {
    /// Full WaveNet model clone (L channel) if slimmable WaveNet architecture.
    pub full_wavenet_model_l: Option<Box<StaticModel>>,
    /// Full WaveNet model clone (R channel) if slimmable WaveNet architecture in stereo setup.
    pub full_wavenet_model_r: Option<Box<StaticModel>>,
    /// Whether the loaded model includes a right-channel model (stereo config).
    /// The slimmable rebuild slices an R model only when this is true.
    pub has_model_r: bool,
    /// Parsed root model data retained on the control thread. The polyphase
    /// (SRI) banks are rebuilt from it off-RT on every oversampling change, so
    /// the model file is never re-read from disk.
    pub model_data: Option<Arc<NamModelData>>,
    /// Architecture name string (e.g. "WaveNet", "LSTM", "Linear").
    pub architecture: String,
    /// Resolved input calibration gain in dB (0.0 when uncalibrated/missing).
    pub input_cal_db: f32,
    /// Resolved output calibration/normalization gain in dB.
    pub output_cal_db: f32,
}

/// Maps a structured loader failure to an actionable remediation hint.
///
/// The engine exposes a typed [`loader::LoadError`] with a stable diagnostic
/// code ([`loader::LoadError::code`]); matching on that code gives each root
/// cause its own hint without fragile message parsing.
pub(crate) fn model_load_hint(e: &loader::LoadError) -> &'static str {
    use neural_amp_modeler_rs::common::diagnostics::NamErrorCode;
    match e.code() {
        NamErrorCode::FileReadError => {
            "The model file could not be read. Check its permissions and that it \
             is a readable .nam/.namb file."
        }
        NamErrorCode::NamJsonUnsupportedVersion | NamErrorCode::NambUnsupportedVersion => {
            "This model was exported by a newer NAM version. Update NAM-Audio-Pipe \
             or re-export the model with a supported version."
        }
        NamErrorCode::UnsupportedArchitecture | NamErrorCode::NamJsonUnsupportedTopology => {
            "The model architecture is not supported by this build. Update \
             NAM-Audio-Pipe or use a supported architecture."
        }
        NamErrorCode::NamJsonUnknownActivation => {
            "The model declares an unknown or invalid activation configuration. \
             Verify primary/secondary activations and re-export the model."
        }
        NamErrorCode::InvalidModelTopology | NamErrorCode::InvalidFeatureTopology => {
            "The model topology or conditioning/gating/FiLM configuration is \
             invalid or inconsistent. Verify layer dimensions and re-export the model."
        }
        NamErrorCode::NamJsonSampleRateMismatch => {
            "A nested submodel sample rate does not match the parent model sample rate. \
             Re-export the model with consistent sample rates."
        }
        NamErrorCode::SequentialSampleRateMismatch => {
            "The model declares conflicting sample rates across its nested \
             submodels and has no root sample rate to reconcile them. \
             Re-export the model with consistent sample rates (e.g. all 48000 Hz)."
        }
        NamErrorCode::WeightCountMismatch | NamErrorCode::LinearWeightCountMismatch => {
            "The number of weights in the file does not match the declared topology. \
             Re-export or verify the model weights."
        }
        NamErrorCode::NamJsonParseError | NamErrorCode::NambInvalidMagic => {
            "The model file is not a valid NAM model (corrupted or truncated). \
             Re-export or re-download it."
        }
        _ => {
            "Verify the model is a valid, supported .nam/.namb file; re-export it \
             if it was produced by another tool."
        }
    }
}

/// Validates that a constructed amp `LoadedModelPair` exposes `1 -> 1` (mono or
/// dual-mono) or `1 -> 2` (mono-in / stereo-out) external channel geometry before
/// publishing diagnostics or pushing `LoadModel`.
///
/// Composite `Sequential` chains with internal multichannel hops (`1 -> 2 -> 1`)
/// are accepted when their outer face is `1 -> 1` or `1 -> 2`; MIMO (`>= 2 in`),
/// `> 2` output channels, `0`-channel, and mismatched `Container` submodels are
/// rejected fail-closed before activation.
fn validate_loaded_amp_pair_geometry(loaded: &loader::LoadedModelPair) -> Result<(), String> {
    use neural_amp_modeler_rs::common::diagnostics::NamErrorCode;

    let Some(ref model_l) = loaded.model_l else {
        return Err("Model load failed: model loader produced no left channel.".to_string());
    };

    validate_host_model_geometry(model_l).map_err(|e| {
        let (in_ch, out_ch) = e.channels();
        let err = loader::LoadError::InvalidTopology {
            code: NamErrorCode::InvalidModelTopology,
            reason: format!(
                "unsupported amp model channel geometry (left: {in_ch}-in/{out_ch}-out; \
                 only 1-in/1-out and 1-in/2-out external models are supported)"
            ),
        };
        format!(
            "Model load failed: {err}\nHint: Only 1-in/1-out and 1-in/2-out external amp models \
             are supported; multi-input, >2-channel, or mismatched container models are rejected before activation."
        )
    })?;
    let (l_in, l_out) = (model_l.in_channels(), model_l.num_output_channels());

    if l_out == 1
        && let Some(model_r) = loaded.model_r.as_deref()
        && let Err((in_ch, out_ch)) = validate_host_model_geometry(model_r)
            .map_err(|e| e.channels())
            .and_then(|()| {
                let (ri, ro) = (model_r.in_channels(), model_r.num_output_channels());
                if ri == l_in && ro == l_out {
                    Ok(())
                } else {
                    Err((ri, ro))
                }
            })
    {
        let err = loader::LoadError::InvalidTopology {
            code: NamErrorCode::InvalidModelTopology,
            reason: format!(
                "unsupported amp model channel geometry (right: {in_ch}-in/{out_ch}-out; \
                 only 1-in/1-out right dual-mono clones are supported)"
            ),
        };
        return Err(format!(
            "Model load failed: {err}\nHint: Right dual-mono amp instance must match left 1-in/1-out geometry."
        ));
    }

    Ok(())
}

/// Encapsulates neural model loading, calibration validation, diagnostics updates, and SPSC dispatch.
///
/// # Errors
///
/// Returns a user-actionable error string when the model fails to load or when
/// explicit calibration / output-mode requirements are missing from model metadata.
pub fn try_load_initial_model(
    model_path: Option<&Path>,
    sys: &SystemSnapshot,
    calibration: CalibrationConfig,
    output_mode_explicit: bool,
    strict_calibration: bool,
    producer: &mut Producer<ParamPayload>,
) -> Result<InitialModelSetup, String> {
    let mut full_wavenet_model_l = None;
    let mut full_wavenet_model_r = None;
    let mut architecture = String::new();
    let mut has_model_r = false;
    let mut model_data: Option<Arc<NamModelData>> = None;
    let mut resolved_cal_db = (0.0f32, 0.0f32);

    if let Some(path) = model_path {
        log::info!("{} Loading model...", "📂".cyan());
        let mut loaded = loader::ModelLoader::from_path(path)
            .channel_mode(loader::ChannelMode::DualMono)
            .load(sys)
            .map_err(|e| format!("Model load failed: {e}\nHint: {}", model_load_hint(&e)))?;

        validate_loaded_amp_pair_geometry(&loaded)?;

        // Coupled 1 -> 2 models generate independent stereo outputs from a single instance;
        // drop any redundant right-channel clone and size fixed-scratch stages off-RT for 4x OS.
        let amp_max_frames =
            neural_amp_modeler_rs::dsp::oversample::OversampleEngine::required_scratch_len(
                neural_amp_modeler_rs::dsp::oversample::OversampleFactor::X4,
                neural_amp_modeler_rs::dsp::pipeline::MAX_RESAMP_BUF,
            );
        let is_coupled_stereo_out = loaded
            .model_l
            .as_deref()
            .is_some_and(|m| m.num_output_channels() > 1);
        if is_coupled_stereo_out {
            loaded.model_r = None;
        }
        if let Some(ref mut ml) = loaded.model_l {
            ml.set_max_buffer_size(amp_max_frames).map_err(|e| {
                format!("Failed to size left model buffer ({amp_max_frames} frames): {e}")
            })?;
        }
        if let Some(ref mut mr) = loaded.model_r {
            mr.set_max_buffer_size(amp_max_frames).map_err(|e| {
                format!("Failed to size right model buffer ({amp_max_frames} frames): {e}")
            })?;
        }

        let cal_meta = ModelCalibrationMeta {
            has_model: true,
            loudness: loaded.loudness(),
            input_level_dbu: loaded.input_level_dbu(),
            output_level_dbu: loaded.output_level_dbu(),
        };
        let resolved_cal = resolve_model_calibration(
            cal_meta,
            calibration,
            output_mode_explicit,
            strict_calibration,
        )?;
        if let Some(warn_msg) = &resolved_cal.warning {
            log::warn!("{} {warn_msg}", "⚠️".yellow());
        }
        resolved_cal_db = (
            20.0 * f64::from(resolved_cal.input_mult).log10() as f32,
            20.0 * f64::from(resolved_cal.output_mult).log10() as f32,
        );

        let model_info = loaded.model_info(path);
        let mem_bytes = loaded.model_memory_bytes().unwrap_or(0);
        let next_architecture = loaded.architecture.clone();
        let next_has_model_r = loaded.model_r.is_some();
        let next_model_data = loaded.model_data.clone();
        let next_sample_rate = loaded.sample_rate;

        let next_full_wavenet_l = loaded.model_l.as_ref().and_then(|m| {
            if let StaticModel::WavenetDyn(w) = m.as_ref() {
                clone_wavenet_for_slimmable_storage(w).ok()
            } else {
                None
            }
        });
        let next_full_wavenet_r = loaded.model_r.as_ref().and_then(|m| {
            if let StaticModel::WavenetDyn(w) = m.as_ref() {
                clone_wavenet_for_slimmable_storage(w).ok()
            } else {
                None
            }
        });

        // Push the prepared model BEFORE mutating global diagnostics so a full
        // command queue fails closed without publishing stale metadata.
        producer
            .push(ParamPayload::LoadModel {
                model_l: loaded.model_l,
                model_r: loaded.model_r,
                input_mult_adj: resolved_cal.input_mult,
                output_mult_adj: resolved_cal.output_mult,
                sample_rate: next_sample_rate,
            })
            .map_err(|_| {
                "Failed to enqueue initial model load: parameter command queue is full.".to_string()
            })?;

        if let Ok(mut name) = ACTIVE_MODEL_NAME.write() {
            *name = path.to_string_lossy().into_owned();
        }
        ACTIVE_SAMPLE_RATE.store(next_sample_rate, Ordering::Relaxed);
        if let Ok(mut info_guard) = ACTIVE_MODEL_INFO.write() {
            *info_guard = Some(model_info);
        }
        ACTIVE_MODEL_MEMORY_BYTES.store(mem_bytes, Ordering::Relaxed);

        architecture = next_architecture;
        has_model_r = next_has_model_r;
        model_data = next_model_data;
        full_wavenet_model_l = next_full_wavenet_l;
        full_wavenet_model_r = next_full_wavenet_r;

        log::info!(
            "{} Calibration: calibrate_input={}, ref={:.1} dBu (in_mult={:.6}), output_mode={} (out_mult={:.6})",
            "🎚️".cyan(),
            if calibration.calibrate_input {
                "on"
            } else {
                "off"
            },
            calibration.input_calibration_level_dbu,
            resolved_cal.input_mult,
            calibration.output_mode,
            resolved_cal.output_mult,
        );
    } else {
        ACTIVE_MODEL_MEMORY_BYTES.store(0, Ordering::Relaxed);
        log::warn!(
            "{} No model loaded — operating in True-Bypass mode (clean audio pass-through).\n  \
             Use --model <file.nam> to load a neural amplifier model.",
            "⚠️".yellow()
        );
    }

    let (input_cal_db, output_cal_db) = resolved_cal_db;
    Ok(InitialModelSetup {
        full_wavenet_model_l,
        full_wavenet_model_r,
        has_model_r,
        model_data,
        architecture,
        input_cal_db,
        output_cal_db,
    })
}

/// Encapsulates neural model loading, terminating with exit code on validation/load failure.
pub fn load_initial_model(
    model_path: Option<&Path>,
    sys: &SystemSnapshot,
    calibration: CalibrationConfig,
    output_mode_explicit: bool,
    strict_calibration: bool,
    producer: &mut Producer<ParamPayload>,
) -> InitialModelSetup {
    match try_load_initial_model(
        model_path,
        sys,
        calibration,
        output_mode_explicit,
        strict_calibration,
        producer,
    ) {
        Ok(setup) => setup,
        Err(msg) => exit::exit_runtime_error(
            exit::ExitKind::Model,
            msg,
            "Verify the model metadata ('loudness', 'input_level_dbu', 'output_level_dbu') \
             or pass --calibrate-input off / --output-mode raw.",
        ),
    }
}
