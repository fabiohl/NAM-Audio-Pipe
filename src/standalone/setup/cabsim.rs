// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use crate::standalone::colors::Colorize;
use neural_amp_modeler_rs::SystemSnapshot;
use neural_amp_modeler_rs::dsp::cabsim::adapter::{CabSimAdapter, CabSimPair};
use neural_amp_modeler_rs::dsp::cabsim::conv::ConvEngine;
use neural_amp_modeler_rs::dsp::pipeline::MAX_RESAMP_BUF;
use rtrb::Producer;
use std::path::Path;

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
