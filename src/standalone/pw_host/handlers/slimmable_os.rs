// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Off-RT WaveNet slimmable slicing and oversampling engine rebuild handlers.

use super::RebuildFailureTracker;
use super::faults::rearm_if_superseded;
#[cfg(feature = "testing")]
use super::faults::testing::{os_fault, slimmable_fault};
use crate::standalone::colors::Colorize;
use neural_amp_modeler_rs::common::diagnostics::{NamErrorCode, SystemSnapshot};
use neural_amp_modeler_rs::common::spsc::{self, RtStatusFlags, SlimModelPair};
use neural_amp_modeler_rs::dsp::oversample::{
    OsEnginePair, OversampleEngine, OversampleFactor, SriBankPair, SriModelBank,
};
use neural_amp_modeler_rs::dsp::pipeline::MAX_RESAMP_BUF;
use neural_amp_modeler_rs::loader::nam_json::NamModelData;
use neural_amp_modeler_rs::models::StaticModel;
use neural_amp_modeler_rs::models::slimmable::{SlicingError, slice_wavenet_model};
use neural_amp_modeler_rs::models::wavenet::WaveNetModelDyn;
use std::sync::atomic::Ordering;

/// Maximum delivery attempts per request generation while the SPSC queue stays
/// full. Leaves the request armed for the first attempts, then retires it until
/// a newer generation arrives so a permanently full queue cannot rebuild
/// forever off-RT.
const MAX_FULL_QUEUE_ATTEMPTS: u32 = 3;

fn record_full_queue_attempt(
    retry_generation: &mut u64,
    retry_attempts: &mut u32,
    generation: u64,
) -> u32 {
    if *retry_generation != generation {
        *retry_generation = generation;
        *retry_attempts = 0;
    }
    *retry_attempts = retry_attempts.saturating_add(1);
    *retry_attempts
}

fn slice_and_prewarm(
    model: &StaticModel,
    target_ch: usize,
    rt_status: &RtStatusFlags,
    generation: u64,
    label: &str,
) -> Result<Option<Box<StaticModel>>, ()> {
    let StaticModel::WavenetDyn(w) = model else {
        log::warn!(
            "Slimmable rebuild rejected: the {label} model is not a sliceable WaveNetDyn — \
             keeping the full model (no retry)."
        );
        return Err(());
    };
    match slice_slimmable_model(w.as_ref(), target_ch, rt_status, generation) {
        Ok(mut slimmed) => {
            slimmed.prewarm();
            Ok(Some(Box::new(StaticModel::WavenetDyn(Box::new(slimmed)))))
        }
        Err(_) => Ok(None),
    }
}

/// Handles WaveNet slimmable channel slicing rebuild.
pub(in crate::standalone::pw_host) fn handle_slimmable_rebuild(
    rt_status: &RtStatusFlags,
    full_wavenet_model_l: Option<&StaticModel>,
    full_wavenet_model_r: Option<&StaticModel>,
    has_model_r: bool,
    _sys: &SystemSnapshot,
    slimmable_producer: &mut rtrb::Producer<Box<SlimModelPair>>,
    failures: &mut RebuildFailureTracker,
) {
    if !rt_status.check_flag_acquire(spsc::RT_STATUS_NEEDS_SLIMMABLE_REBUILD) {
        return;
    }
    let target_ch = rt_status.requested_slimmable_ch.load(Ordering::Relaxed) as usize;
    let generation = rt_status
        .requested_slimmable_generation
        .load(Ordering::Acquire);

    // Re-check after the generation load. The RT loader lowers this flag with
    // `Release` before bumping the generation, so a builder that observes a
    // newer generation is guaranteed to observe the withdrawal here and never
    // builds a pair from the replaced full model.
    if !rt_status.check_flag_acquire(spsc::RT_STATUS_NEEDS_SLIMMABLE_REBUILD) {
        return;
    }

    if target_ch < 4 {
        log::warn!(
            "Slimmable rebuild rejected: target channel {target_ch} < 4 — keeping the full \
             model (no retry)."
        );
        rearm_if_superseded(
            rt_status,
            spsc::RT_STATUS_NEEDS_SLIMMABLE_REBUILD,
            &rt_status.requested_slimmable_generation,
            generation,
        );
        return;
    }
    let Some(m_l) = full_wavenet_model_l else {
        log::warn!(
            "Slimmable rebuild rejected: no full WaveNet model is loaded — keeping the full \
             model (no retry)."
        );
        rearm_if_superseded(
            rt_status,
            spsc::RT_STATUS_NEEDS_SLIMMABLE_REBUILD,
            &rt_status.requested_slimmable_generation,
            generation,
        );
        return;
    };

    if failures.slimmable_failed_generation == generation {
        return;
    }

    let model_l = match slice_and_prewarm(m_l, target_ch, rt_status, generation, "loaded") {
        Ok(Some(m)) => m,
        Ok(None) => {
            failures.slimmable_failed_generation = generation;
            rt_status.set_flag(spsc::RT_STATUS_SLIMMABLE_SLICE_FAILED);
            rearm_if_superseded(
                rt_status,
                spsc::RT_STATUS_NEEDS_SLIMMABLE_REBUILD,
                &rt_status.requested_slimmable_generation,
                generation,
            );
            return;
        }
        Err(()) => {
            rearm_if_superseded(
                rt_status,
                spsc::RT_STATUS_NEEDS_SLIMMABLE_REBUILD,
                &rt_status.requested_slimmable_generation,
                generation,
            );
            return;
        }
    };

    let model_r = if has_model_r {
        let Some(m_r) = full_wavenet_model_r else {
            log::warn!(
                "Slimmable rebuild rejected: stereo configuration requested but the R model \
                 is absent — keeping the full model (no retry)."
            );
            rearm_if_superseded(
                rt_status,
                spsc::RT_STATUS_NEEDS_SLIMMABLE_REBUILD,
                &rt_status.requested_slimmable_generation,
                generation,
            );
            return;
        };
        match slice_and_prewarm(m_r, target_ch, rt_status, generation, "R") {
            Ok(Some(m)) => Some(m),
            Ok(None) => {
                failures.slimmable_failed_generation = generation;
                rt_status.set_flag(spsc::RT_STATUS_SLIMMABLE_SLICE_FAILED);
                rearm_if_superseded(
                    rt_status,
                    spsc::RT_STATUS_NEEDS_SLIMMABLE_REBUILD,
                    &rt_status.requested_slimmable_generation,
                    generation,
                );
                return;
            }
            Err(()) => {
                rearm_if_superseded(
                    rt_status,
                    spsc::RT_STATUS_NEEDS_SLIMMABLE_REBUILD,
                    &rt_status.requested_slimmable_generation,
                    generation,
                );
                return;
            }
        }
    } else {
        None
    };

    failures.slimmable_failed_generation = 0;

    let pair = Box::new(SlimModelPair::new(
        generation,
        target_ch,
        Some(model_l),
        model_r,
    ));
    if slimmable_producer.push(pair).is_err() {
        let attempts = record_full_queue_attempt(
            &mut failures.slimmable_full_retry_generation,
            &mut failures.slimmable_full_retry_attempts,
            generation,
        );
        if attempts >= MAX_FULL_QUEUE_ATTEMPTS {
            log::error!(
                "[E3100 | PARAM_CHANNEL_FULL] Slimmable model channel stayed full after \
                 {attempts} delivery attempts for generation {generation} (target_ch={target_ch}) — \
                 keeping the previous model until a newer request arrives."
            );
            failures.slimmable_failed_generation = generation;
            rearm_if_superseded(
                rt_status,
                spsc::RT_STATUS_NEEDS_SLIMMABLE_REBUILD,
                &rt_status.requested_slimmable_generation,
                generation,
            );
            return;
        }
        log::warn!(
            "[E3100 | PARAM_CHANNEL_FULL] Slimmable model channel full — retry \
             {attempts}/{MAX_FULL_QUEUE_ATTEMPTS} for generation {generation} \
             (target_ch={target_ch}); the audio engine is overloaded."
        );
        return;
    }
    failures.slimmable_full_retry_attempts = 0;
    failures.slimmable_full_retry_generation = 0;
    rearm_if_superseded(
        rt_status,
        spsc::RT_STATUS_NEEDS_SLIMMABLE_REBUILD,
        &rt_status.requested_slimmable_generation,
        generation,
    );
}

fn slice_slimmable_model(
    model: &WaveNetModelDyn,
    target_ch: usize,
    _rt_status: &RtStatusFlags,
    _generation: u64,
) -> Result<WaveNetModelDyn, SlicingError> {
    #[cfg(feature = "testing")]
    if slimmable_fault::inject(_rt_status, _generation) {
        return Err(SlicingError::ZeroChannelCount);
    }
    slice_wavenet_model(model, target_ch)
}

fn build_os_pair(
    factor: OversampleFactor,
    _generation: u64,
    _rt_status: &RtStatusFlags,
) -> (
    Result<OversampleEngine, NamErrorCode>,
    Result<OversampleEngine, NamErrorCode>,
) {
    #[cfg(feature = "testing")]
    if os_fault::inject(_rt_status, _generation) {
        return (
            Err(NamErrorCode::OutOfMemory),
            Err(NamErrorCode::OutOfMemory),
        );
    }
    (
        OversampleEngine::new(factor, MAX_RESAMP_BUF),
        OversampleEngine::new(factor, MAX_RESAMP_BUF),
    )
}

/// The outcome of resolving the effective oversampling factor for a rebuild.
struct EffectiveFactor {
    /// The factor the engines are built for.
    factor: OversampleFactor,
    /// The polyphase bank pair, when the requested factor could be honored.
    sri: Option<SriBankPair>,
}

/// Resolves the effective oversampling factor and the polyphase bank pair.
///
/// This is the single decision point shared by the startup path and the
/// runtime rebuild path, so the two can never disagree about which factor is
/// in effect (and therefore about the declared latency).
///
/// The rules are:
///
/// * `Off` — Zero-Touch. Nothing is built and the half-band engines stay
///   bypassed.
/// * A coupled topology (D1), a `Linear` model (intelligent bypass) or an
///   allocation failure (D4) — the applied factor degrades to `Off`: no
///   rate-shift, no half-band filter in the hot-path and `0 spl` of
///   oversampling latency. The model keeps running in its native rate, the
///   only rate it was trained for, instead of being rate-shifted into a tonal
///   shift.
/// * Missing retained data — the factor is preserved and the half-band engines
///   carry the oversampling, because the degradation is not caused by the model
///   itself.
fn resolve_effective_factor(
    factor: OversampleFactor,
    generation: u64,
    model_data: Option<&NamModelData>,
    has_model_r: bool,
) -> EffectiveFactor {
    if factor == OversampleFactor::Off {
        return EffectiveFactor {
            factor: OversampleFactor::Off,
            sri: None,
        };
    }
    let Some(data) = model_data else {
        log::warn!(
            "SRI oversampling bank skipped — no retained model data; using the half-band oversampler"
        );
        return EffectiveFactor { factor, sri: None };
    };
    // A `Linear` model is an identity under oversampling: the factor degrades
    // to `Off` *before* any bank is built, so no half-band filter can end up
    // in the hot-path.
    if data.architecture == "Linear" {
        log::warn!(
            "Oversampling factor {factor:?} requested but the model is Linear (oversampling is \
             an identity); degrading to Off (0 spl)"
        );
        return EffectiveFactor {
            factor: OversampleFactor::Off,
            sri: None,
        };
    }
    let bank_l = match SriModelBank::from_config(data, factor, MAX_RESAMP_BUF) {
        Ok(bank) => bank,
        Err(e) => {
            log::warn!(
                "[E5000 | OUT_OF_MEMORY] SRI oversampling bank allocation failed ({e:?}) — \
                 degrading the applied factor to Off (zero rate-shift, 0 spl)"
            );
            return EffectiveFactor {
                factor: OversampleFactor::Off,
                sri: None,
            };
        }
    };
    if !bank_l.is_sri_supported() {
        log::warn!(
            "Oversampling factor {factor:?} requested but the model has an unsupported coupled topology; \
             degrading to Off"
        );
        return EffectiveFactor {
            factor: OversampleFactor::Off,
            sri: None,
        };
    }
    if bank_l.is_bypass() {
        log::warn!(
            "Oversampling factor {factor:?} requested but the model degenerates to the \
             intelligent bypass; degrading to Off (0 spl)"
        );
        return EffectiveFactor {
            factor: OversampleFactor::Off,
            sri: None,
        };
    }
    let bank_r = if has_model_r && !bank_l.is_coupled_1x2() {
        match SriModelBank::from_config(data, factor, MAX_RESAMP_BUF) {
            Ok(bank) => Some(Box::new(bank)),
            Err(e) => {
                log::warn!(
                    "[E5000 | OUT_OF_MEMORY] SRI oversampling bank allocation failed ({e:?}) — \
                     degrading the applied factor to Off (zero rate-shift, 0 spl)"
                );
                return EffectiveFactor {
                    factor: OversampleFactor::Off,
                    sri: None,
                };
            }
        }
    } else {
        None
    };
    let footprint = bank_l.memory_bytes() + bank_r.as_deref().map_or(0, SriModelBank::memory_bytes);
    log::info!("SRI oversampling bank built (factor {factor:?}, footprint {footprint} bytes)");
    EffectiveFactor {
        factor,
        sri: Some(SriBankPair {
            generation,
            l: Box::new(bank_l),
            r: bank_r,
        }),
    }
}

/// Handles oversampling engine dynamic rebuild.
///
/// The polyphase bank pair, when one can be built, travels in the same
/// envelope as the half-band engines so both install atomically on the RT side.
pub(in crate::standalone::pw_host) fn handle_oversample_rebuild(
    rt_status: &RtStatusFlags,
    _sys: &SystemSnapshot,
    os_producer: &mut rtrb::Producer<Box<OsEnginePair>>,
    failures: &mut RebuildFailureTracker,
    os_scratch_len: usize,
    model_data: Option<&NamModelData>,
    has_model_r: bool,
) {
    if !rt_status.check_flag_acquire(spsc::RT_STATUS_NEEDS_OS_REBUILD) {
        return;
    }
    let generation = rt_status.requested_os_generation.load(Ordering::Acquire);
    if failures.os_failed_generation == generation {
        return;
    }
    let factor_val = rt_status.requested_os_factor.load(Ordering::Relaxed);
    let requested = OversampleFactor::from_f32(factor_val as f32);
    let required = OversampleEngine::required_scratch_len(requested, MAX_RESAMP_BUF);
    if required > os_scratch_len {
        log::error!(
            "[E2004 | OS_SCRATCH_CAPACITY] Oversample swap to {factor:?} rejected: the scratch \
             buffers were sized for the initial factor at startup \
             (allocated={os_scratch_len}, required={required}). Audio continues with the \
             previous factor — restart NAM-Audio-Pipe with the new --oversample to apply it.",
            factor = requested,
            os_scratch_len = os_scratch_len,
        );
        failures.os_failed_generation = generation;
        rearm_if_superseded(
            rt_status,
            spsc::RT_STATUS_NEEDS_OS_REBUILD,
            &rt_status.requested_os_generation,
            generation,
        );
        return;
    }
    // The effective factor is resolved *before* the half-band engines are
    // built: a coupled topology (D1), a `Linear` model or an OOM
    // (D4) degrades the factor to `Off`, so the engines carry no rate-shift
    // and the declared oversampling latency is `0 spl`.
    let effective = resolve_effective_factor(requested, generation, model_data, has_model_r);
    let factor = effective.factor;
    match build_os_pair(factor, generation, rt_status) {
        (Ok(os_l), Ok(os_r)) => {
            failures.os_failed_generation = 0;
            let mut pair = OsEnginePair::new(generation, Box::new(os_l), Box::new(os_r));
            if let Some(sri) = effective.sri {
                pair = pair.with_sri(sri);
            }
            let pair = Box::new(pair);
            log::info!(
                "{} Oversampling factor changed to {:?}",
                "🔄".cyan(),
                factor,
            );
            if os_producer.push(pair).is_err() {
                let attempts = record_full_queue_attempt(
                    &mut failures.os_full_retry_generation,
                    &mut failures.os_full_retry_attempts,
                    generation,
                );
                if attempts >= MAX_FULL_QUEUE_ATTEMPTS {
                    log::error!(
                        "[E3100 | PARAM_CHANNEL_FULL] OS engine channel stayed full after \
                         {attempts} delivery attempts for generation {generation} — keeping \
                         the previous oversampling state until a newer request arrives."
                    );
                    failures.os_failed_generation = generation;
                    rearm_if_superseded(
                        rt_status,
                        spsc::RT_STATUS_NEEDS_OS_REBUILD,
                        &rt_status.requested_os_generation,
                        generation,
                    );
                    return;
                }
                log::warn!(
                    "[E3100 | PARAM_CHANNEL_FULL] OS engine channel full — retry \
                     {attempts}/{MAX_FULL_QUEUE_ATTEMPTS} for generation {generation}; \
                     the audio engine is overloaded."
                );
                return;
            }
            failures.os_full_retry_attempts = 0;
            failures.os_full_retry_generation = 0;
            rearm_if_superseded(
                rt_status,
                spsc::RT_STATUS_NEEDS_OS_REBUILD,
                &rt_status.requested_os_generation,
                generation,
            );
        }
        (Err(e), _) | (_, Err(e)) => {
            log::error!(
                "[E5000 | OUT_OF_MEMORY] Failed to rebuild oversample engine ({e}) — audio \
                 will continue with the previous oversampling state; retried only when a \
                 newer oversampling request arrives."
            );
            failures.os_failed_generation = generation;
            rearm_if_superseded(
                rt_status,
                spsc::RT_STATUS_NEEDS_OS_REBUILD,
                &rt_status.requested_os_generation,
                generation,
            );
        }
    }
}
