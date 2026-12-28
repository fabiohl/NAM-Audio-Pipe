// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! COMMAND RECEPTION (SPSC Channel) — engine `RtSwapDrain` integration.
//! Processes commands from the command-line interface or control system (volume, model, noise gate).
//!
//! # Command Budgeting
//!
//! The callback drains under fixed per-quantum budgets so a continuously
//! refilling producer can never monopolize the audio thread:
//! - Scalar parameters (`InputGain`, `OutputGain`, `GateConfig`,
//!   `SlimOverride`) are consumed at most [`MAX_PARAM_BUDGET`] per callback and
//!   coalesced latest-wins inside the budget.
//! - Structural commands (`LoadModel`, and the dedicated swap channels drained
//!   by the other RT modules) apply at most [`STRUCTURAL_SWAPS_PER_CALLBACK`]
//!   per callback; obsolete intermediate commands are discarded to the GC
//!   cascade (coalescing) and the excess is parked in a deferred slot resolved
//!   at the start of the next callback.
//! - When the scalar budget is exhausted with commands still queued, the
//!   `RT_STATUS_PARAM_QUEUE_BACKLOG` flag records the occurrence for the main
//!   thread (telemetry only; no command is ever lost).
//!
//! # Canonical structural-swap scheduler
//!
//! The hand-rolled 3-phase protocol previously duplicated here (and in the
//! resampler/cabsim/slimmable/OS drains) was migrated to the engine's
//! canonical scheduler (`NeuralAmpModeler-rs/common/spsc/swap.rs`):
//!
//! - The four dedicated boxed channels (`Consumer<Box<P>>` for resampler /
//!   cab-sim / slimmable / oversample) instantiate
//!   [`neural_amp_modeler_rs::common::spsc::RtSwapDrain`] directly with
//!   per-family [`neural_amp_modeler_rs::common::spsc::RtSwapHandler`]s — the
//!   ring types match `SwapRing` exactly, so no reimplementation remains.
//! - The mixed `Consumer<ParamPayload>` ring adopts the contract: this module
//!   implements the canonical 3-phase protocol verbatim (Phase 0
//!   deferred-resolution → Phase 1 bounded drain with latest-wins coalescing →
//!   Phase 2 budgeted apply-or-park), preserving the historical tuning (1
//!   structural swap/callback shared budget, 16-pop scalar window, backlog
//!   flag). Contract adoption (not direct instantiation) because `ParamPayload`
//!   is carried unboxed — wrapping pops into `Box` would allocate on the RT
//!   path.
//!
//! ## Empirical Composite Bound
//!
//! Measured under continuous simultaneous saturation across all 5 RT drains
//! (resampler, cabsim, parameters, slimmable, OS):
//! // Measured: pops/callback p99=32, max=32 (nominal ceiling 48), duration p99=0.94 us (0.28% of 333 us deadline)
//! As the p99 drain execution time (0.94 µs) is far below 10% of the 333 µs deadline
//! at quantum=16 (33.3 µs threshold), the nominal ceiling of ~48 pops per callback
//! is safe without requiring an additional global shared drain budget.

#[cfg(test)]
use neural_amp_modeler_rs::common::spsc::SlimModelPair;
use neural_amp_modeler_rs::common::spsc::{
    GcItem, GcOverflowBuffer, GcSink, ParamPayload, RT_STATUS_NEEDS_OS_REBUILD,
    RT_STATUS_PARAM_QUEUE_BACKLOG, RT_STATUS_STRUCTURAL_DEFERRED, RT_STATUS_STRUCTURAL_SUPERSEDED,
    RtStatusFlags, SwapBudget, SwapTunables,
};
use neural_amp_modeler_rs::dsp::adaptive::{AdaptiveCompute, SlimOverride};
use neural_amp_modeler_rs::dsp::gate::GateParams;
#[cfg(test)]
use neural_amp_modeler_rs::dsp::oversample::{OsEnginePair, OversampleEngine};
use neural_amp_modeler_rs::models::StaticModel;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
pub use super::os_swap::drain_os_engines;
pub use super::os_swap::{OsSwapDrain, drain_os_engines_with_status, os_swap_drain};
pub use super::slimmable_swap::{
    SlimmableSwapDrain, drain_slimmable_models, slimmable_swap_drain, try_slimmable_rebuild,
};

/// Maximum number of structural swaps applied per audio callback, shared across
/// every RT swap drain (resampler, cab-sim, model pair, oversampling). Heavy
/// state movement is bounded to one transaction per audio quantum.
pub const STRUCTURAL_SWAPS_PER_CALLBACK: usize = 1;

/// Maximum number of payloads popped from a single structural SPSC channel per
/// audio callback (coalescing window). Bounds the drain loop even when the
/// producer refills the ring continuously. The channels have capacity 4, so
/// this window covers the full queue plus producer refills.
pub const STRUCTURAL_POPS_PER_CALLBACK: usize = 8;

/// Maximum number of `ParamPayload` commands consumed per audio callback —
/// the scalar parameter budget. Scalar commands inside the budget are
/// coalesced latest-wins; the excess is left in the ring for the next callback
/// and flagged via `RT_STATUS_PARAM_QUEUE_BACKLOG`.
pub const MAX_PARAM_BUDGET: usize = 16;

/// Raises `RT_STATUS_STRUCTURAL_DEFERRED` (+ monotonic counter, `Relaxed`) —
/// pipe-side mirror of the engine scheduler's internal `flag_deferred`.
#[inline(always)]
fn flag_structural_deferred(rt_status: &RtStatusFlags) {
    rt_status.set_flag(RT_STATUS_STRUCTURAL_DEFERRED);
    rt_status
        .structural_deferred_total
        .fetch_add(1, Ordering::Relaxed);
}

/// Raises `RT_STATUS_STRUCTURAL_SUPERSEDED` (+ monotonic counter, `Relaxed`) —
/// pipe-side mirror of the engine scheduler's internal `flag_superseded`.
#[inline(always)]
fn flag_structural_superseded(rt_status: &RtStatusFlags) {
    rt_status.set_flag(RT_STATUS_STRUCTURAL_SUPERSEDED);
    rt_status
        .structural_superseded_total
        .fetch_add(1, Ordering::Relaxed);
}

/// Parks a structural command in the deferred slot without emitting
/// `drop_in_place` for a previous occupant on the RT thread.
///
/// The 3-phase protocol only parks into an empty slot: Phase 0 resolves the
/// deferred command with `take()` first, and Phase 2 only runs for a candidate
/// that was never parked. `mem::forget` keeps the polymorphic `drop_glue` out
/// of this callback in release builds; the debug assertion turns a protocol
/// violation into a test failure instead of a silent leak.
#[inline(always)]
fn park_param_payload(slot: &mut Option<ParamPayload>, payload: ParamPayload) {
    debug_assert!(
        slot.is_none(),
        "deferred ParamPayload slot must be empty before parking"
    );
    std::mem::forget(slot.replace(payload));
}

/// [`SwapTunables`] for the four dedicated structural swap drains
/// (resampler, cab-sim, slimmable, oversample): tuning preserved
/// (1 shared swap/callback, 8-pop coalescing window, no backlog flag —
/// the pop-cap truncation flag reports saturation instead).
pub(crate) const fn structural_swap_tunables() -> SwapTunables {
    SwapTunables {
        pops_per_callback: STRUCTURAL_POPS_PER_CALLBACK,
        swaps_per_callback: STRUCTURAL_SWAPS_PER_CALLBACK,
        backlog_flag: false,
    }
}

/// COMMAND RECEPTION (SPSC Channel)
/// Processes commands from the command-line interface or control system (volume, model, noise gate).
///
/// Contract adoption of the engine's canonical 3-phase protocol
/// ([`neural_amp_modeler_rs::common::spsc::RtSwapDrain`], adopted verbatim;
/// see the module docs): scalar parameters
/// are coalesced latest-wins inside the [`MAX_PARAM_BUDGET`] window (handler
/// side — the canonical "handler owns scalar-coalescing policy" pattern, with
/// the flush after the drain), `LoadModel` structural swaps obey the shared
/// [`STRUCTURAL_SWAPS_PER_CALLBACK`] budget and park in `deferred` when
/// exhausted (the budget-exhausted structural head stays queued — FIFO
/// intact), and a non-empty channel after the budget raises
/// `RT_STATUS_PARAM_QUEUE_BACKLOG`.
///
/// Returns `(param_changed, pops)` — the coalesced-parameter signal plus the
/// exact number of `ParamPayload` payloads consumed in this callback.
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "FFI design or complex DSP kernel signature required by construction"
)]
pub fn receive_commands(
    consumer: &mut rtrb::Consumer<ParamPayload>,
    deferred: &mut Option<ParamPayload>,
    budget: &mut SwapBudget,
    model_input_mult_adj: &mut f32,
    model_output_mult_adj: &mut f32,
    current_nam_rate: &mut u32,
    active_model_l: &mut Option<Box<neural_amp_modeler_rs::models::StaticModel>>,
    active_model_r: &mut Option<Box<neural_amp_modeler_rs::models::StaticModel>>,
    gc_producer: &mut rtrb::Producer<GcItem>,
    parking_lot: &mut [Option<GcItem>; 16],
    parking_lot_dirty: &AtomicBool,
    gc_overflow_for_process: &GcOverflowBuffer,
    rt_status_for_process: &Arc<RtStatusFlags>,
    user_input_gain_mult: &mut f32,
    user_output_gain_mult: &mut f32,
    smoother_input_gain: &mut neural_amp_modeler_rs::dsp::smoother::ParamSmoother,
    smoother_output_gain: &mut neural_amp_modeler_rs::dsp::smoother::ParamSmoother,
    smoother_cal_in: &mut neural_amp_modeler_rs::dsp::smoother::ParamSmoother,
    smoother_cal_out: &mut neural_amp_modeler_rs::dsp::smoother::ParamSmoother,
    gate_params: &mut GateParams,
    threshold_open_sq: &mut f32,
    threshold_close_sq: &mut f32,
    adaptive: &mut AdaptiveCompute,
) -> (bool, usize) {
    // Handler-side coalescing locals (canonical "handler owns scalar-coalescing
    // policy" pattern; flushed after the drain).
    let mut pending_input_gain: Option<f32> = None;
    let mut pending_output_gain: Option<f32> = None;
    let mut pending_gate: Option<GateParams> = None;
    let mut pending_slim_override: Option<SlimOverride> = None;
    let mut param_changed = false;

    let mut gc = GcSink {
        producer: gc_producer,
        parking_lot,
        overflow: gc_overflow_for_process,
        rt_status: rt_status_for_process,
        parking_lot_dirty: Some(parking_lot_dirty),
    };

    // Phase 0 — resolve a `LoadModel` deferred by the previous callback. It is
    // causally before everything still in the ring, so it applies first; a
    // newer `LoadModel` already queued supersedes it (latest-wins coalescing).
    // `LoadModel` carries no request generation — it is never stale.
    if let Some(payload) = deferred.take() {
        let head_same_key = consumer
            .peek()
            .is_ok_and(|head| matches!(head, ParamPayload::LoadModel { .. }));
        if head_same_key {
            // A newer same-key command is already queued (latest-wins): the
            // parked command is obsolete and cascades to GC.
            discard_load_model(payload, &mut gc, rt_status_for_process);
        } else if budget.can_apply() {
            install_load_model(
                payload,
                model_input_mult_adj,
                model_output_mult_adj,
                smoother_cal_in,
                smoother_cal_out,
                current_nam_rate,
                active_model_l,
                active_model_r,
                &mut gc,
                rt_status_for_process,
                adaptive,
            );
            budget.consume();
            param_changed = true;
        } else {
            // Budget exhausted and nothing newer queued: re-park.
            park_param_payload(deferred, payload);
            flag_structural_deferred(rt_status_for_process);
        }
    }

    // Phase 1 — bounded drain with latest-wins coalescing (canonical
    // `bounded_drain` for the mixed ring): light scalars install inline into
    // handler locals (never parked), `LoadModel` payloads collapse into the
    // single window candidate (same-key coalescing is free and proceeds even
    // when the budget is exhausted). The budget-exhausted structural head
    // stays queued (FIFO intact) and the drain stops — everything behind it is
    // causally after it.
    let mut candidate: Option<ParamPayload> = None;
    let mut pops = 0usize;
    let mut stopped_on_structural_budget = false;
    while pops < MAX_PARAM_BUDGET {
        // Classify the head without detaching it from the ring (rtrb peek is
        // `Result`-based; the ring is never empty-mid-loop for a parked
        // payload — an unresolvable structural head stays queued).
        let Ok(head) = consumer.peek() else {
            break;
        };
        if !matches!(head, ParamPayload::LoadModel { .. }) {
            // Light scalar: applies inline, never parked, never coalesced by
            // the scheduler.
            if let Ok(payload) = consumer.pop() {
                pops += 1;
                match payload {
                    ParamPayload::InputGain(mult) => {
                        pending_input_gain = Some(mult);
                        std::mem::forget(payload);
                    }
                    ParamPayload::OutputGain(mult) => {
                        pending_output_gain = Some(mult);
                        std::mem::forget(payload);
                    }
                    ParamPayload::GateConfig(params) => {
                        pending_gate = Some(params);
                        std::mem::forget(payload);
                    }
                    ParamPayload::SlimOverride(ov) => {
                        pending_slim_override = Some(ov);
                        std::mem::forget(payload);
                    }
                    // Lightweight request (atomics only): the actual engine
                    // swap is budgeted when the delivered engines are drained
                    // in `drain_os_engines`. Latest value wins by overwrite.
                    ParamPayload::SetOversample(factor) => {
                        rt_status_for_process
                            .requested_os_factor
                            .store(factor.to_f32() as u32, Ordering::Relaxed);
                        rt_status_for_process
                            .requested_os_generation
                            .fetch_add(1, Ordering::Release);
                        rt_status_for_process.set_flag_release(RT_STATUS_NEEDS_OS_REBUILD);
                        std::mem::forget(payload);
                    }
                    // Defensive guard: a `LoadModel` appearing here violates the
                    // classification invariant. Rather than panicking or dropping
                    // on the audio thread, route its heap boxes to the GC cascade.
                    unexpected @ ParamPayload::LoadModel { .. } => {
                        discard_load_model(unexpected, &mut gc, rt_status_for_process);
                    }
                    // Unknown variants (engine is `#[non_exhaustive]`): retire
                    // any heap payload off-RT via the GC cascade.
                    _ => payload.discard_off_rt(&mut gc),
                }
            }
            continue;
        }
        // Structural: same-key coalescing happens even when the budget is
        // exhausted (free coalescing — no budget, no slot).
        if candidate.is_some() {
            if let Ok(payload) = consumer.pop() {
                pops += 1;
                // An intermediate current `LoadModel` is obsolete — its boxes
                // are discarded to the GC cascade (latest-wins).
                if let Some(older) = candidate.replace(payload) {
                    discard_load_model(older, &mut gc, rt_status_for_process);
                }
            }
            continue;
        }
        if !budget.can_apply() {
            // Budget exhausted with a structural at the head: it is deferred
            // (stays queued, FIFO intact) and the drain stops.
            flag_structural_deferred(rt_status_for_process);
            stopped_on_structural_budget = true;
            break;
        }
        // Budget available: pop and make this payload the single candidate.
        // (The canonical flush-install arm for a pending different-key
        // candidate is unreachable in this single-key family — structurally
        // faithful rather than special-cased away.)
        if let Ok(payload) = consumer.pop() {
            pops += 1;
            candidate = Some(payload);
        }
    }

    // End-of-drain telemetry: only raise the scalar backlog warning when the
    // scalar drain budget was genuinely exhausted (not when a structural command
    // paused the queue under the 1/callback structural budget).
    if !stopped_on_structural_budget && !consumer.is_empty() {
        rt_status_for_process.set_flag(RT_STATUS_PARAM_QUEUE_BACKLOG);
    }

    // Phase 2 — resolve the window candidate under the shared budget; a
    // budget-exhausted candidate parks in the deferred slot for the next
    // callback (latest-wins against anything queued behind it).
    if let Some(payload) = candidate {
        if budget.can_apply() {
            install_load_model(
                payload,
                model_input_mult_adj,
                model_output_mult_adj,
                smoother_cal_in,
                smoother_cal_out,
                current_nam_rate,
                active_model_l,
                active_model_r,
                &mut gc,
                rt_status_for_process,
                adaptive,
            );
            budget.consume();
            param_changed = true;
        } else {
            park_param_payload(deferred, payload);
            flag_structural_deferred(rt_status_for_process);
        }
    }

    // after_drain — apply the coalesced scalar parameters (latest-wins).
    if let Some(mult) = pending_input_gain {
        *user_input_gain_mult = mult;
        smoother_input_gain.set_target(mult);
        param_changed = true;
    }
    if let Some(mult) = pending_output_gain {
        *user_output_gain_mult = mult;
        smoother_output_gain.set_target(mult);
        param_changed = true;
    }
    if let Some(params) = pending_gate {
        let open_lin =
            neural_amp_modeler_rs::math::dsp::gain_lut::db_to_linear_fast(params.threshold_open_db);
        let close_lin = neural_amp_modeler_rs::math::dsp::gain_lut::db_to_linear_fast(
            params.threshold_close_db,
        );
        *threshold_open_sq = open_lin * open_lin;
        *threshold_close_sq = close_lin * close_lin;
        *gate_params = params;
    }
    if let Some(ov) = pending_slim_override {
        adaptive.set_slim_override(ov);
    }

    (param_changed, pops)
}

/// Withdraws the WaveNet slimmable registration and any pending rebuild
/// request after a non-slimmable model (or no model) is installed.
///
/// Bumping the rebuild generation makes any in-flight pair built from the
/// previous full model stale, so the RT drain discards it instead of swapping
/// channels derived from a model that is no longer active.
#[cold]
fn forget_wavenet_slimmable_registration(
    adaptive: &mut AdaptiveCompute,
    rt_status_for_process: &RtStatusFlags,
) {
    adaptive.clear_wavenet_registration_rt();
    // Order matters: lower the request with `Release` *before* bumping the
    // generation. A builder that observes the new generation through its
    // `Acquire` load is then guaranteed to observe the lowered flag on its
    // post-read re-check and abandons the now-obsolete full model.
    rt_status_for_process
        .clear_flag_release(neural_amp_modeler_rs::common::spsc::RT_STATUS_NEEDS_SLIMMABLE_REBUILD);
    rt_status_for_process
        .requested_slimmable_generation
        .fetch_add(1, Ordering::Release);
}

/// Installs a `LoadModel` payload atomically: swaps both active channel
/// pointers, injects the RT status, and cascades the replaced models to GC.
/// `#[cold]` — a structural apply, never the per-block hot path.
#[cold]
#[expect(
    clippy::too_many_arguments,
    reason = "Real-time callback signature with SPSC queues, parking lot, and dirty flag"
)]
fn install_load_model(
    payload: ParamPayload,
    model_input_mult_adj: &mut f32,
    model_output_mult_adj: &mut f32,
    smoother_cal_in: &mut neural_amp_modeler_rs::dsp::smoother::ParamSmoother,
    smoother_cal_out: &mut neural_amp_modeler_rs::dsp::smoother::ParamSmoother,
    current_nam_rate: &mut u32,
    active_model_l: &mut Option<Box<neural_amp_modeler_rs::models::StaticModel>>,
    active_model_r: &mut Option<Box<neural_amp_modeler_rs::models::StaticModel>>,
    gc: &mut GcSink<'_>,
    rt_status_for_process: &Arc<RtStatusFlags>,
    adaptive: &mut AdaptiveCompute,
) {
    let ParamPayload::LoadModel {
        model_l,
        model_r,
        input_mult_adj,
        output_mult_adj,
        sample_rate,
    } = payload
    else {
        // Defensive: non-LoadModel variants carry no heap allocations, so early
        // returning drops nothing on RT and avoids panicking.
        return;
    };

    let initial_load = active_model_l.is_none() && active_model_r.is_none();
    if model_l.is_some() || model_r.is_some() {
        *model_input_mult_adj = input_mult_adj;
        *model_output_mult_adj = output_mult_adj;
        smoother_cal_in.set_target(input_mult_adj);
        smoother_cal_out.set_target(output_mult_adj);
        *current_nam_rate = sample_rate;
    } else {
        *model_input_mult_adj = 1.0;
        *model_output_mult_adj = 1.0;
        smoother_cal_in.set_target(1.0);
        smoother_cal_out.set_target(1.0);
        *current_nam_rate = 48_000;
    }
    if initial_load {
        // The first model defines the startup calibration; snapping avoids an
        // audible first-block fade from unity. Subsequent swaps keep ramping.
        smoother_cal_in.snap_to_target();
        smoother_cal_out.snap_to_target();
    }

    let old_l = std::mem::replace(active_model_l, model_l);
    if let Some(model) = active_model_l.as_mut() {
        model.inject_rt_status_rt(rt_status_for_process);
        if let StaticModel::WavenetDyn(w) = model.as_ref() {
            adaptive.set_wavenet_full_ch_rt(w.ch(), model.is_slimmable_capable());
        } else {
            forget_wavenet_slimmable_registration(adaptive, rt_status_for_process);
        }
    } else {
        // No model loaded: the previous WaveNet topology (and any still-latched
        // slimmable request) no longer applies.
        forget_wavenet_slimmable_registration(adaptive, rt_status_for_process);
    }
    let old_r = std::mem::replace(active_model_r, model_r);
    if let Some(model) = active_model_r {
        model.inject_rt_status_rt(rt_status_for_process);
    }

    if let Some(old) = old_l {
        gc.retire(GcItem::Model(old));
    }
    if let Some(old) = old_r {
        gc.retire(GcItem::Model(old));
    }
}

/// Discards an obsolete `LoadModel` payload to the GC cascade (command
/// coalescing — latest-wins). Its model boxes drop off-RT; the payload is
/// never applied and never dropped on the audio thread.
#[cold]
fn discard_load_model(
    payload: ParamPayload,
    gc: &mut GcSink<'_>,
    rt_status_for_process: &Arc<RtStatusFlags>,
) {
    let ParamPayload::LoadModel {
        model_l, model_r, ..
    } = payload
    else {
        // Defensive: non-LoadModel variants carry no heap allocations, so early
        // returning drops nothing on RT and avoids panicking.
        return;
    };
    if let Some(model) = model_l {
        gc.retire(GcItem::Model(model));
    }
    if let Some(model) = model_r {
        gc.retire(GcItem::Model(model));
    }
    flag_structural_superseded(rt_status_for_process);
}

#[cfg(test)]
#[path = "commands_test.rs"]
mod commands_test;
