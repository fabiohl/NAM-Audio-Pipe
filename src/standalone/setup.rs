// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Setup and initialization helpers for off-RT resources and SPSC channels.

use crate::standalone::calibration::{
    CalibrationConfig, ModelCalibrationMeta, resolve_model_calibration,
};
use crate::standalone::{colors::Colorize, exit};
use neural_amp_modeler_rs::SystemSnapshot;
use neural_amp_modeler_rs::common::diagnostics::{
    ACTIVE_MODEL_INFO, ACTIVE_MODEL_MEMORY_BYTES, ACTIVE_MODEL_NAME, ACTIVE_SAMPLE_RATE,
};
use neural_amp_modeler_rs::common::spsc::{self, ParamPayload, SpscChannels};
use neural_amp_modeler_rs::dsp::cabsim::adapter::{CabSimAdapter, CabSimPair};
use neural_amp_modeler_rs::dsp::cabsim::conv::ConvEngine;
use neural_amp_modeler_rs::dsp::pipeline::MAX_RESAMP_BUF;
use neural_amp_modeler_rs::loader;
use neural_amp_modeler_rs::loader::nam_json::NamModelData;
use neural_amp_modeler_rs::loader::validate_host_model_geometry;
use neural_amp_modeler_rs::models::slimmable::clone_wavenet_for_slimmable_storage;
use neural_amp_modeler_rs::models::{NamModel, StaticModel};
use rtrb::Producer;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Isolate the setup of SPSC lock-free communication channels between host and audio thread.
///
/// # Errors
///
/// Propagates [`spsc::SpscSetupError`] when [`spsc::SPSC_CAPACITY`] is invalid
/// (zero, or its ring capacity computation overflows).
pub fn setup_communication_channels() -> Result<SpscChannels, spsc::SpscSetupError> {
    spsc::setup_spsc(spsc::SPSC_CAPACITY)
}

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
fn model_load_hint(e: &loader::LoadError) -> &'static str {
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
            let _ = ml.set_max_buffer_size(amp_max_frames);
        }
        if let Some(ref mut mr) = loaded.model_r {
            let _ = mr.set_max_buffer_size(amp_max_frames);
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

        if let Ok(mut name) = ACTIVE_MODEL_NAME.write() {
            *name = path.to_string_lossy().into_owned();
        }
        ACTIVE_SAMPLE_RATE.store(loaded.sample_rate, Ordering::Relaxed);

        architecture = loaded.architecture.clone();

        let model_info = loaded.model_info(path);
        if let Ok(mut info_guard) = ACTIVE_MODEL_INFO.write() {
            *info_guard = Some(model_info);
        }
        let mem_bytes = loaded.model_memory_bytes().unwrap_or(0);
        ACTIVE_MODEL_MEMORY_BYTES.store(mem_bytes, Ordering::Relaxed);

        has_model_r = loaded.model_r.is_some();
        model_data = loaded.model_data.clone();

        full_wavenet_model_l = loaded.model_l.as_ref().and_then(|m| {
            if let StaticModel::WavenetDyn(w) = m.as_ref() {
                clone_wavenet_for_slimmable_storage(w).ok()
            } else {
                None
            }
        });

        full_wavenet_model_r = loaded.model_r.as_ref().and_then(|m| {
            if let StaticModel::WavenetDyn(w) = m.as_ref() {
                clone_wavenet_for_slimmable_storage(w).ok()
            } else {
                None
            }
        });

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

        let _ = producer.push(ParamPayload::LoadModel {
            model_l: loaded.model_l,
            model_r: loaded.model_r,
            input_mult_adj: resolved_cal.input_mult,
            output_mult_adj: resolved_cal.output_mult,
            sample_rate: loaded.sample_rate,
        });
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

/// Preserved original cab-sim IR kept for rate-calibrated rebuilds:
/// the raw samples and the rate they were recorded at.
pub struct InitialCabSimIr {
    /// Original left/mono IR samples at `source_rate`.
    pub raw_samples: Vec<f32>,
    /// Scalar gain (dB) applied by the selected IR level policy.
    pub policy_gain_db: f32,
    /// Original right IR samples when the source WAV is stereo.
    pub raw_samples_r: Option<Vec<f32>>,
    /// Sample rate of `raw_samples` (the IR file's native rate).
    pub source_rate: u32,
}

/// Derives the CabSim convolution partition from the `--cabsim-partition`
/// policy.
///
/// The policy (exact set `{32, 64, 128, 256}`, default `128`) is an
/// installation-time choice that fixes the cab-sim algorithmic latency at
/// exactly `partition_size` samples — decoupled from the host quantum, which
/// only flows through the block-agnostic `process_block` driver. The value
/// is clamped to the safe domain `[16, MAX_RESAMP_BUF]` before any
/// `ConvEngine` is instantiated, so an out-of-domain request can never
/// allocate an oversized FFT structure off-RT (defense-in-depth: the CLI
/// already fails fast on out-of-set values).
pub(crate) fn initial_cabsim_partition_size(cabsim_partition: u32) -> usize {
    (cabsim_partition as usize).clamp(16, MAX_RESAMP_BUF)
}

/// Encapsulates impulse response (Cab-Sim) loading, convolution pair assembly,
/// and SPSC dispatch.
///
/// The IR is loaded at its **native** rate (`target_rate = 0`: no resampling)
/// and a stereo-decoupled [`CabSimPair`] (independent L/R adapters) is built
/// and dispatched. The original samples and source rate are preserved: the
/// pair is recalibrated for the applied host output rate on the first rebuild
/// — never at the model rate, since the cab-sim stage runs after the return
/// to host rate. The partition comes from the `--cabsim-partition` policy
/// (never from the host quantum), so the published algorithmic latency is a
/// startup-stable choice of the user.
///
/// # Errors
///
/// An explicitly requested IR (`--cab <FILE>`) that fails to load is **fatal**
/// by default: the caller turns the `Err` into a
/// [`crate::standalone::exit::ExitKind::CabIr`] exit so a typo never silently
/// degrades to "amp without cabinet". Passing `true` for `cab_optional`
/// (`--cab-optional`) restores the graceful `warn` + `Ok(None)` contract.
pub fn load_initial_cabsim(
    cab_path: Option<&Path>,
    cabsim_partition: u32,
    cab_optional: bool,
    ir_level_policy: crate::standalone::cli_domain::IrLevelPolicy,
    cabsim_producer: &mut Producer<Box<neural_amp_modeler_rs::common::spsc::CabSimSwapPayload>>,
) -> anyhow::Result<Option<InitialCabSimIr>> {
    let Some(cab_path) = cab_path else {
        return Ok(None);
    };

    let partition_size = initial_cabsim_partition_size(cabsim_partition);

    match neural_amp_modeler_rs::dsp::cabsim::loader::CabSimLoadedIr::load_from_path(
        cab_path,
        0,
        neural_amp_modeler_rs::dsp::cabsim::IrLevelPolicy::Preserved,
    ) {
        Ok(loaded) => {
            let source_rate = loaded.original_rate;
            let raw_samples = loaded.samples_l;
            let raw_samples_r = loaded.samples_r;
            // Build policy-applied kernels from the preserved raw channels so
            // later partition/rate rebuilds re-apply the policy exactly once.
            let mut kernel_l = raw_samples.clone();
            let mut kernel_r = raw_samples_r.clone();
            let policy_gain_db = match kernel_r.as_mut() {
                Some(right) => neural_amp_modeler_rs::dsp::cabsim::apply_ir_level_policy_stereo(
                    &mut kernel_l,
                    right,
                    ir_level_policy,
                    source_rate,
                ),
                None => neural_amp_modeler_rs::dsp::cabsim::apply_ir_level_policy(
                    &mut kernel_l,
                    ir_level_policy,
                    source_rate,
                ),
            };
            let build_adapter = |samples: &[f32]| {
                ConvEngine::new(samples, partition_size)
                    .map_err(|e| anyhow::anyhow!("Cab-sim engine init: {e}"))
                    .and_then(|engine| {
                        CabSimAdapter::new(Box::new(engine))
                            .map_err(|e| anyhow::anyhow!("Cab-sim adapter init: {e:?}"))
                    })
            };
            let ir_is_mono = kernel_r.as_deref().is_none_or(|r| r == kernel_l.as_slice());
            let l = build_adapter(&kernel_l)?;
            let r = match kernel_r.as_deref() {
                Some(right) => build_adapter(right)?,
                None => build_adapter(&kernel_l)?,
            };
            log::info!(
                "{} IR level policy {} applied: {:+.2} dB ({} channel{})",
                "🎚️".cyan(),
                ir_level_policy,
                policy_gain_db,
                if raw_samples_r.is_some() { 2 } else { 1 },
                if raw_samples_r.is_some() { "s" } else { "" },
            );
            // Publish the exact real latency of the cab-sim stage: the UPOLS
            // partition is causal, so the adapter stays silent for exactly
            // `partition_size` samples (`CabSimAdapter::latency_samples`).
            // The milliseconds figure uses the IR native rate as the
            // reference; the pair is recalibrated to the host rate on the
            // first rebuild, where the handler republishes the latency at the
            // applied rate.
            log::info!(
                "{} Cab-sim IR loaded: {} ({} Hz, {} partitions, FFT={}, \
                 latency={} samples = {:.2} ms @ {} Hz)",
                "🎛️".cyan(),
                cab_path.display(),
                source_rate,
                l.num_partitions(),
                l.engine().fft_size(),
                l.latency_samples(),
                l.latency_samples() as f64 * 1000.0 / f64::from(source_rate.max(1)),
                source_rate,
            );
            let pair = CabSimPair::new(Box::new(l), Box::new(r), source_rate, ir_is_mono);
            let _ = cabsim_producer.push(Box::new(
                neural_amp_modeler_rs::common::spsc::CabSimSwapPayload::new(
                    0,
                    Some(Box::new(pair)),
                ),
            ));
            Ok(Some(InitialCabSimIr {
                raw_samples,
                raw_samples_r,
                policy_gain_db,
                source_rate,
            }))
        }
        Err(e) => {
            if cab_optional {
                log::warn!(
                    "{} Cab-sim IR load failed: {} — continuing without cab-sim \
                     (--cab-optional)",
                    "⚠️".yellow(),
                    e
                );
                Ok(None)
            } else {
                Err(anyhow::anyhow!("Cab-sim IR load failed: {e}"))
            }
        }
    }
}

/// Loads the single exclusive cabinet slot (`.wav` IR or 1-in/1-out `.nam`/`.namb` model)
/// and dispatches the initial runtime structure over the matching SPSC ring.
pub fn load_initial_cabinet(
    cab_path: Option<&Path>,
    cabsim_partition: u32,
    cab_optional: bool,
    ir_level_policy: crate::standalone::cli_domain::IrLevelPolicy,
    cabsim_producer: &mut Producer<Box<neural_amp_modeler_rs::common::spsc::CabSimSwapPayload>>,
    cab_nam_producer: &mut Producer<crate::standalone::cabinet::PipeCabNamPayload>,
    sys: &SystemSnapshot,
) -> anyhow::Result<Option<crate::standalone::cabinet::InitialCabSetup>> {
    use crate::standalone::cabinet::{
        CabAssetKind, InitialCabSetup, PipeCabNamPayload, build_cab_nam_slot,
        disambiguate_cab_path, parse_and_validate_cab_nam,
    };

    let Some(cab_path) = cab_path else {
        return Ok(None);
    };
    let display_name = disambiguate_cab_path(cab_path);

    let result: anyhow::Result<InitialCabSetup> = (|| {
        let bytes = std::fs::read(cab_path)
            .map_err(|e| anyhow::anyhow!("Failed to read '{}': {e}", cab_path.display()))?;
        let kind = CabAssetKind::detect(cab_path, &bytes)?;
        match kind {
            CabAssetKind::WavIr => {
                // Delegate WAV loading through the canonical UPOLS path; we already checked readability.
                let ir = load_initial_cabsim(
                    Some(cab_path),
                    cabsim_partition,
                    false,
                    ir_level_policy,
                    cabsim_producer,
                )?
                .ok_or_else(|| anyhow::anyhow!("WAV IR load returned None"))?;
                Ok(InitialCabSetup::WavIr {
                    raw_samples: ir.raw_samples,
                    raw_samples_r: ir.raw_samples_r,
                    policy_gain_db: ir.policy_gain_db,
                    source_rate: ir.source_rate,
                    display_name: display_name.clone(),
                })
            }
            CabAssetKind::NamModel | CabAssetKind::NambModel => {
                let (_, meta) = parse_and_validate_cab_nam(&bytes, kind)?;
                let slot = build_cab_nam_slot(&bytes, kind, &display_name, 48_000, sys)?;
                let lat = slot.latency_samples();
                let source_rate = slot.source_rate;
                log::info!(
                    "{} Cabinet [{}] loaded: {} ({}, {} Hz, unity gain; latency={} samples @ 48000 Hz)",
                    "🎛️".cyan(),
                    kind.badge(),
                    display_name,
                    meta.architecture,
                    source_rate,
                    lat,
                );
                let _ = cab_nam_producer.push(PipeCabNamPayload::from_slot(0, slot));
                Ok(InitialCabSetup::Nam {
                    raw_bytes: bytes,
                    kind,
                    source_rate,
                    display_name: display_name.clone(),
                    meta,
                })
            }
        }
    })();

    match result {
        Ok(setup) => Ok(Some(setup)),
        Err(e) => {
            if cab_optional {
                log::warn!(
                    "{} Cabinet load failed ({}): {} — continuing without cabinet (--cab-optional)",
                    "⚠️".yellow(),
                    display_name,
                    e
                );
                Ok(None)
            } else {
                Err(e)
            }
        }
    }
}

#[cfg(test)]
#[path = "setup_test.rs"]
mod setup_test;
