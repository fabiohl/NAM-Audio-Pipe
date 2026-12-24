// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Off-RT CabSim IR and neural cabinet dynamic rebuild handlers.

use super::faults::rearm_if_superseded;
use super::{RebuildFailureTracker, RetainedCab};
use crate::standalone::colors::Colorize;
use neural_amp_modeler_rs::common::diagnostics::SystemSnapshot;
use neural_amp_modeler_rs::common::spsc::{self, CabSimSwapPayload, RtStatusFlags};
use neural_amp_modeler_rs::dsp::cabsim::adapter::CabSimPair;
use neural_amp_modeler_rs::dsp::pipeline::MAX_RESAMP_BUF;
use std::sync::atomic::Ordering;

/// Takes the retained payload when it still belongs to `generation`.
/// A payload built for a superseded request is dropped here, off the RT thread.
fn take_retained_cab(failures: &mut RebuildFailureTracker, generation: u64) -> Option<RetainedCab> {
    let retained = failures.cabsim_retained.take()?;
    (retained.generation() == generation).then_some(retained)
}

/// Pushes `payload` for `generation`. On a full channel the payload is retained in
/// `failures` (not rebuilt) and `false` is returned; on success the request is
/// cleared when it is still current.
fn deliver_or_retain<T>(
    rt_status: &RtStatusFlags,
    generation: u64,
    producer: &mut rtrb::Producer<T>,
    failures: &mut RebuildFailureTracker,
    payload: T,
    retain: impl FnOnce(T) -> RetainedCab,
) -> bool {
    match producer.push(payload) {
        Ok(()) => {
            rearm_if_superseded(
                rt_status,
                spsc::RT_STATUS_NEEDS_CABSIM_REBUILD,
                &rt_status.requested_cabsim_generation,
                generation,
            );
            true
        }
        Err(rtrb::PushError::Full(payload)) => {
            failures.cabsim_retained = Some(retain(payload));
            false
        }
    }
}

/// Handles CabSim IR dynamic rebuild (partition policy and rate calibration).
#[expect(
    clippy::too_many_arguments,
    reason = "The IR rebuild needs the raw IR pair and its rate and policy, the request flags, the system snapshot, the swap channel and the retry tracker"
)]
pub(in crate::standalone::pw_host) fn handle_cabsim_rebuild(
    rt_status: &RtStatusFlags,
    ir_raw_samples: Option<&[f32]>,
    ir_raw_samples_r: Option<&[f32]>,
    ir_source_rate: u32,
    ir_level_policy: crate::standalone::cli_domain::IrLevelPolicy,
    _sys: &SystemSnapshot,
    cabsim_producer: &mut rtrb::Producer<Box<CabSimSwapPayload>>,
    failures: &mut RebuildFailureTracker,
) -> Option<u32> {
    if !rt_status.check_flag_acquire(spsc::RT_STATUS_NEEDS_CABSIM_REBUILD) {
        return None;
    }
    let generation = rt_status
        .requested_cabsim_generation
        .load(Ordering::Acquire);
    if let Some(RetainedCab::Ir { latency, payload }) = take_retained_cab(failures, generation) {
        if !deliver_or_retain(
            rt_status,
            generation,
            cabsim_producer,
            failures,
            payload,
            |payload| RetainedCab::Ir { latency, payload },
        ) {
            log::debug!(
                "[E3100 | PARAM_CHANNEL_FULL] Cab-sim payload for generation {generation} is still waiting for channel space; not rebuilt."
            );
            return None;
        }
        return Some(latency);
    }
    let requested_partition = rt_status
        .requested_cabsim_partition_size
        .load(Ordering::Relaxed) as usize;
    let target_host_rate = rt_status.requested_cabsim_host_rate.load(Ordering::Relaxed);
    if requested_partition == 0 || target_host_rate == 0 {
        return None;
    }
    let partition_size = requested_partition.clamp(16, MAX_RESAMP_BUF);
    if partition_size != requested_partition {
        log::warn!(
            "Requested cabsim partition_size {} clamped to {}",
            requested_partition,
            partition_size
        );
    }
    let Some(raw_samples) = ir_raw_samples else {
        rt_status.clear_flag_relaxed(spsc::RT_STATUS_NEEDS_CABSIM_REBUILD);
        return Some(0);
    };

    match build_cabsim_pair(
        raw_samples,
        ir_raw_samples_r,
        ir_source_rate,
        target_host_rate,
        partition_size,
        ir_level_policy,
    ) {
        Ok(pair) => {
            let latency_samples = pair.l.latency_samples();
            let latency_ms = latency_samples as f64 * 1000.0 / f64::from(target_host_rate);
            log::info!(
                "{} Cab-sim IR rebuilt: rate={} Hz, partition_size={} ({} partitions, FFT={}, \
                 latency={} samples = {:.2} ms)",
                "🔄".cyan(),
                target_host_rate,
                partition_size,
                pair.l.num_partitions(),
                pair.l.engine().fft_size(),
                latency_samples,
                latency_ms,
            );
            let latency = latency_samples as u32;
            let payload = Box::new(CabSimSwapPayload::new(generation, Some(Box::new(pair))));
            if !deliver_or_retain(
                rt_status,
                generation,
                cabsim_producer,
                failures,
                payload,
                |payload| RetainedCab::Ir { latency, payload },
            ) {
                log::warn!(
                    "[E3100 | PARAM_CHANNEL_FULL] Cab-sim rebuild channel full — the built \
                     swap is retained and re-offered without rebuilding; the audio engine is \
                     overloaded (partition={}, PW={} Hz).",
                    partition_size,
                    target_host_rate
                );
                return None;
            }
            Some(latency)
        }
        Err(e) => {
            log::error!(
                "[E4103 | CABSIM_BUILD_FAILED] Failed to rebuild Cab-sim IR ({} -> {} Hz, partition={}): {e:#} \
                 — bypassing cab-sim. The engine will run without cabinet simulation until a \
                 successful rebuild or the IR is cleared.",
                ir_source_rate,
                target_host_rate,
                partition_size,
            );
            let payload = Box::new(CabSimSwapPayload::new(generation, None));
            if !deliver_or_retain(
                rt_status,
                generation,
                cabsim_producer,
                failures,
                payload,
                |payload| RetainedCab::Ir {
                    latency: 0,
                    payload,
                },
            ) {
                log::warn!(
                    "[E3100 | PARAM_CHANNEL_FULL] Cab-sim bypass channel full — the bypass \
                     swap is retained and re-offered without rebuilding; the audio engine is \
                     overloaded."
                );
                return None;
            }
            Some(0)
        }
    }
}

/// Handles dynamic host-rate recalibration of a loaded 1-in/1-out neural cabinet (`.nam`/`.namb`).
pub(in crate::standalone::pw_host) fn handle_cabinet_nam_rebuild(
    rt_status: &RtStatusFlags,
    raw_bytes: &[u8],
    kind: crate::standalone::cabinet::CabAssetKind,
    display_name: &str,
    sys: &SystemSnapshot,
    cab_nam_producer: &mut rtrb::Producer<crate::standalone::cabinet::PipeCabNamPayload>,
    failures: &mut RebuildFailureTracker,
) -> Option<u32> {
    if !rt_status.check_flag_acquire(spsc::RT_STATUS_NEEDS_CABSIM_REBUILD) {
        return None;
    }
    let generation = rt_status
        .requested_cabsim_generation
        .load(Ordering::Acquire);
    let target_host_rate = rt_status.requested_cabsim_host_rate.load(Ordering::Relaxed);
    if target_host_rate == 0 {
        return None;
    }
    if let Some(RetainedCab::Nam { latency, payload }) = take_retained_cab(failures, generation) {
        if !deliver_or_retain(
            rt_status,
            generation,
            cab_nam_producer,
            failures,
            payload,
            |payload| RetainedCab::Nam { latency, payload },
        ) {
            log::debug!(
                "[E3100 | PARAM_CHANNEL_FULL] Neural cabinet payload for generation {generation} is still waiting for channel space; not rebuilt."
            );
            return None;
        }
        return Some(latency);
    }

    match crate::standalone::cabinet::build_cab_nam_slot(
        raw_bytes,
        kind,
        display_name,
        target_host_rate,
        sys,
    ) {
        Ok(slot) => {
            let lat = slot.latency_samples();
            log::info!(
                "{} Cabinet [{}] recalibrated for host rate {} Hz (latency={} samples)",
                "🔄".cyan(),
                kind.badge(),
                target_host_rate,
                lat,
            );
            let payload =
                crate::standalone::cabinet::PipeCabNamPayload::from_slot(generation, slot);
            if !deliver_or_retain(
                rt_status,
                generation,
                cab_nam_producer,
                failures,
                payload,
                |payload| RetainedCab::Nam {
                    latency: lat,
                    payload,
                },
            ) {
                log::warn!(
                    "[E3100 | PARAM_CHANNEL_FULL] Neural cabinet channel full — the built slot is retained and re-offered without rebuilding (PW={} Hz).",
                    target_host_rate
                );
                return None;
            }
            Some(lat)
        }
        Err(e) => {
            log::error!(
                "[E4103 | CABSIM_BUILD_FAILED] Failed to recalibrate neural cabinet [{}] ({} Hz): {e:#}",
                kind.badge(),
                target_host_rate,
            );
            let partition = rt_status
                .requested_cabsim_partition_size
                .load(Ordering::Relaxed);
            let payload = crate::standalone::cabinet::PipeCabNamPayload::failed(
                generation,
                kind,
                target_host_rate,
                partition,
            );
            if !deliver_or_retain(
                rt_status,
                generation,
                cab_nam_producer,
                failures,
                payload,
                |payload| RetainedCab::Nam {
                    latency: 0,
                    payload,
                },
            ) {
                log::warn!(
                    "[E3100 | PARAM_CHANNEL_FULL] Neural cabinet failure notice channel full — the notice is retained and re-offered without rebuilding (PW={} Hz).",
                    target_host_rate
                );
                return None;
            }
            Some(0)
        }
    }
}

/// Resamples an IR to the target rate with unit DC gain.
///
/// `resample_ir_aligned` already preserves unit DC gain because the
/// interpolating resampler cancels its internal `src / dst` factor; an
/// extra `dst / src` scaling would double-scale the convolution gain.
fn resample_ir_unit_dc(samples: &[f32], src: u32, dst: u32) -> anyhow::Result<Vec<f32>> {
    neural_amp_modeler_rs::dsp::cabsim::resample_ir_aligned(samples, src, dst)
        .map_err(|e| anyhow::anyhow!("IR resample ({src} -> {dst} Hz): {e}"))
}

/// Builds a stereo-decoupled [`CabSimPair`] from the preserved original IR.
fn build_cabsim_pair(
    raw_samples: &[f32],
    raw_samples_r: Option<&[f32]>,
    ir_source_rate: u32,
    target_host_rate: u32,
    partition_size: usize,
    policy: crate::standalone::cli_domain::IrLevelPolicy,
) -> anyhow::Result<CabSimPair> {
    if raw_samples.is_empty() {
        anyhow::bail!("IR has no samples");
    }
    let resample_or_clone = |samples: &[f32]| -> anyhow::Result<Vec<f32>> {
        if ir_source_rate != 0 && ir_source_rate != target_host_rate {
            resample_ir_unit_dc(samples, ir_source_rate, target_host_rate)
        } else {
            Ok(samples.to_vec())
        }
    };
    let mut left = resample_or_clone(raw_samples)?;
    let mut right = raw_samples_r.map(resample_or_clone).transpose()?;
    match right.as_mut() {
        Some(r) => {
            let _ = neural_amp_modeler_rs::dsp::cabsim::apply_ir_level_policy_stereo(
                &mut left,
                r,
                policy,
                target_host_rate,
            );
        }
        None => {
            let _ = neural_amp_modeler_rs::dsp::cabsim::apply_ir_level_policy(
                &mut left,
                policy,
                target_host_rate,
            );
        }
    }

    let pair = CabSimPair::from_samples(&left, right.as_deref(), target_host_rate, partition_size)
        .map_err(|e| anyhow::anyhow!("CabSimPair: {e}"))?;
    Ok(*pair)
}
