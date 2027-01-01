// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! PipeWire host execution — dual-stream topology setup, DSP bridge allocation,
//! CPU affinity locking, main control loop, bounded backend reconnection
//! and graceful shutdown.

use super::capture::state::{CaptureState, RtHostChannels};
use super::handlers;
use super::observe_rt_panic;
use super::output_pw::AppState;
use super::playback;
use super::reconnect::{ReconnectCycle, ReconnectPolicy};
use super::run_lifecycle::{
    RetryDecision, finalize_host_shutdown, handle_attempt_error, reset_bridge_and_drain_gc,
    run_control_housekeeping,
};
use super::wakeup::ControlPlaneWakeup;
use super::{PipewireHostConfig, SharedBackendStatus};
use super::{bridge, identity, latency};
use crate::recording::alert::RecordingAlert;
use crate::recording::guard::{RecordingWorkerGuard, RecordingWorkerOutcome};
use crate::recording::transport::RecordingSender;
use crate::standalone::rt_setup;
use neural_amp_modeler_rs::common::spsc::{
    GcItem, GcOverflowBuffer, ParamPayload, ResamplerSwapPayload, RtStatusFlags, SHUTDOWN,
    SlimModelPair,
};
use pipewire as pw;
use rtrb::Consumer;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

mod control;
mod setup;
mod teardown;

/// Optional neural cabinet and bypass configuration passed to [`run_pipewire_host_with_cabinet`].
#[derive(Default)]
pub struct HostCabinetOptions {
    /// Loaded neural cabinet asset bytes/metadata for host-rate renegotiation off-RT.
    pub initial_nam_cab: Option<crate::standalone::cabinet::InitialCabSetup>,
    /// Unboxed SPSC ring for neural cabinet slot swaps/rate recalibration.
    pub cab_nam_channels: Option<(
        rtrb::Producer<crate::standalone::cabinet::PipeCabNamPayload>,
        rtrb::Consumer<crate::standalone::cabinet::PipeCabNamPayload>,
    )>,
    /// Initial cabinet bypass state (`--cab-bypass`).
    pub cab_bypass: bool,
}

/// Runs the full PipeWire host loop with the canonical cabinetless / WAV IR contract.
#[expect(
    clippy::too_many_arguments,
    reason = "FFI design or complex DSP kernel signature required by construction"
)]
pub fn run_pipewire_host(
    consumer: Consumer<ParamPayload>,
    gc_producer: rtrb::Producer<GcItem>,
    gc_overflow: Arc<GcOverflowBuffer>,
    resampler_consumer: Consumer<Box<ResamplerSwapPayload>>,
    resampler_producer: rtrb::Producer<Box<ResamplerSwapPayload>>,
    cabsim_consumer: Consumer<Box<neural_amp_modeler_rs::common::spsc::CabSimSwapPayload>>,
    cabsim_producer: rtrb::Producer<Box<neural_amp_modeler_rs::common::spsc::CabSimSwapPayload>>,
    rt_status: Arc<RtStatusFlags>,
    config: PipewireHostConfig,
    gc_consumer: Consumer<GcItem>,
    slimmable_consumer: Consumer<Box<SlimModelPair>>,
    os_consumer: Consumer<Box<neural_amp_modeler_rs::dsp::oversample::OsEnginePair>>,
    recording_worker: Option<RecordingWorkerGuard>,
) -> anyhow::Result<Option<RecordingWorkerOutcome>> {
    run_pipewire_host_with_cabinet(
        consumer,
        gc_producer,
        gc_overflow,
        resampler_consumer,
        resampler_producer,
        cabsim_consumer,
        cabsim_producer,
        rt_status,
        config,
        gc_consumer,
        slimmable_consumer,
        os_consumer,
        recording_worker,
        HostCabinetOptions::default(),
    )
}

/// Runs the full PipeWire host loop with single-slot cabinet (WAV or 1x1/1x2 NAM/NAMB) and bypass support.
///
/// Architecture: Apps → [Capture: Audio/Sink] → process(DSP) → DspBridge → [Playback: Stream/Output] → Hardware.
/// Both streams share `node.group` / `node.link-group`, while `StreamFlags::TRIGGER`
/// and `PlaybackTriggerSlot` (`pw_stream_trigger_process`) enforce causal
/// intra-quantum `capture → playback` ordering with zero extra quantum latency.
/// DSP state and SPSC channels survive bounded daemon reconnect cycles via heap
/// `Box`es reached through raw pointers.
#[expect(
    clippy::too_many_arguments,
    reason = "FFI design or complex DSP kernel signature required by construction"
)]
pub fn run_pipewire_host_with_cabinet(
    consumer: Consumer<ParamPayload>,
    gc_producer: rtrb::Producer<GcItem>,
    gc_overflow: Arc<GcOverflowBuffer>,
    resampler_consumer: Consumer<Box<ResamplerSwapPayload>>,
    mut resampler_producer: rtrb::Producer<Box<ResamplerSwapPayload>>,
    cabsim_consumer: Consumer<Box<neural_amp_modeler_rs::common::spsc::CabSimSwapPayload>>,
    mut cabsim_producer: rtrb::Producer<
        Box<neural_amp_modeler_rs::common::spsc::CabSimSwapPayload>,
    >,
    rt_status: Arc<RtStatusFlags>,
    config: PipewireHostConfig,
    mut gc_consumer: Consumer<GcItem>,
    slimmable_consumer: Consumer<Box<SlimModelPair>>,
    os_consumer: Consumer<Box<neural_amp_modeler_rs::dsp::oversample::OsEnginePair>>,
    mut recording_worker: Option<RecordingWorkerGuard>,
    mut cabinet: HostCabinetOptions,
) -> anyhow::Result<Option<RecordingWorkerOutcome>> {
    let PipewireHostConfig {
        buffer_size,
        cabsim_partition,
        sys,
        ir_raw_samples,
        ir_raw_samples_r,
        ir_source_rate,
        full_wavenet_model_l,
        full_wavenet_model_r,
        has_model_r,
        model_data,
        mut slimmable_producer,
        mut os_producer,
        oversample,
        cpu_receipt,
        fail_fast,
        reconnect_timeout,
        gate_config,
        gate_mode,
        stream_status,
        recording_status,
        banner,
        activation,
        ir_level_policy,
        output_limit,
        dc_blocker,
    } = config;

    let reconnect_policy = build_reconnect_policy(fail_fast, reconnect_timeout);

    let mut recording_alert = recording_status.as_ref().map(|_| RecordingAlert::new());
    let recording_enabled = recording_worker.is_some();

    let bridge_ptr = match bridge::try_allocate_dsp_bridge() {
        Ok(ptr) => ptr,
        Err(e) => {
            log::error!(
                "[E5000 | OUT_OF_MEMORY] DSP bridge allocation failed ({e}); shutting down host."
            );
            return Err(anyhow::Error::new(e)
                .context("[E5000 | OUT_OF_MEMORY] DSP bridge allocation failed"));
        }
    };
    // SAFETY: `bridge_ptr` points to the heap-immortal `DspBridge` just allocated;
    // no stream (and therefore no RT Writer/Reader) exists yet.
    unsafe { &mut *bridge_ptr.as_ptr() }.prime_silence(buffer_size.max(1) as usize);

    let (mut rt_state, mut cab_nam_producer, nam_cab_source, os_scratch_len) = init_capture_state(
        &sys,
        oversample,
        gate_config,
        gate_mode,
        activation,
        dc_blocker,
        cabsim_partition,
        &ir_raw_samples,
        ir_source_rate,
        &mut cabinet,
        resampler_consumer,
        cabsim_consumer,
        slimmable_consumer,
        os_consumer,
    );

    let mut rt_channels = Box::new(RtHostChannels {
        param_consumer: consumer,
        gc_producer,
        gc_overflow: gc_overflow.clone(),
    });
    let rate_for_param = rt_state.shared_target_rate.clone();

    let mut dummy_recording_sender = RecordingSender::none();
    let mut rt_parking_lot: [Option<GcItem>; 16] = Default::default();
    let rt_parking_lot_dirty = AtomicBool::new(false);

    let target_cpu = cpu_receipt.selected_cpu;
    let _cpu_dma_lock = rt_setup::lock_cpu_c_states();

    let wakeup = ControlPlaneWakeup::new();
    let stream_status = stream_status.unwrap_or_else(|| Arc::new(super::StreamStatusFlags::new()));
    let mut backend_init =
        SharedBackendStatus::with_rt_and_stream_status(rt_status.clone(), stream_status);
    backend_init.bind_wakeup(wakeup.clone());
    let backend_status = Arc::new(backend_init);
    rt_state.stream_status = Some(Arc::clone(backend_status.stream_status()));
    let backend_for_capture = backend_status.clone();
    let backend_for_playback = backend_status.clone();
    let recording_failed = recording_worker
        .as_ref()
        .and_then(RecordingWorkerGuard::failed_flag)
        .cloned();

    let mut reconnect = ReconnectCycle::new(reconnect_policy);
    let backend_failure: Option<(&'static str, String)>;
    // Failure from an episode that was allowed to reconnect but whose recovery
    // has not yet been confirmed by healthy streaming. Carried across the new
    // instance and cleared only by `note_stream_stability` returning Restored.
    let mut pending_failure: Option<(&'static str, String)> = None;
    let mut rebuild_failures = handlers::RebuildFailureTracker::default();
    let mut teardown_guard: Option<super::status::TeardownGuard<'_>> = None;
    let mut banner_emitted = false;
    // Control-loop GC drains reuse this slot array; only the RT callback owns
    // the separate `rt_parking_lot` while the stream is live.
    let mut control_parking_lot: [Option<GcItem>; 16] = Default::default();

    'host: loop {
        rt_state.thread_configured = false;
        // A fresh stream instance must not inherit a format-violation mute from
        // the previous graph if the new one never re-emits a `Format` event.
        backend_status.stream_status().reset_format_contract();
        // Playback-thread divergence is a per-instance measurement window; a
        // cumulative counter from the previous graph would otherwise be
        // reported as if it happened in the new episode.
        backend_status
            .stream_status()
            .reset_playback_thread_divergence();
        backend_status
            .stream_status()
            .reset_playback_trigger_errors();

        // Derive every raw pointer to host-owned state afresh per instance,
        // only after the owner's pre-stream writes above are complete and
        // before the streams can touch them. No residual raw pointer survives
        // the ordered teardown below (streams/loop dropped, then
        // `reset_bridge_and_drain_gc` re-takes `&mut rt_parking_lot`), so the
        // next iteration re-derives from exclusive ownership. This keeps the
        // Stacked/Tree Borrows provenance clean across bounded reconnects.
        let state_ptr: *mut CaptureState = &raw mut *rt_state;
        let channels_ptr: *mut RtHostChannels = &raw mut *rt_channels;
        let rec_ptr: *mut RecordingSender = match &mut recording_worker {
            Some(guard) => &raw mut *guard.sender_slot(),
            None => &raw mut dummy_recording_sender,
        };
        let parking_lot_ptr: *mut [Option<GcItem>; 16] = &raw mut rt_parking_lot;
        let parking_lot_dirty_ptr: *const AtomicBool = &raw const rt_parking_lot_dirty;

        // Declared before `thread_loop` so unwind drop order joins all PipeWire
        // threads before releasing this instance's playback role claim.
        let playback_claim_guard = teardown::PlaybackClaimGuard::new();

        // SAFETY: `pipewire::init()` was called in `main()`, `PW_THREAD_LOOP_NAME` is
        // static null-terminated, and the loop is stopped & dropped at instance teardown.
        let thread_loop = match unsafe {
            pw::thread_loop::ThreadLoopBox::new(Some(identity::PW_THREAD_LOOP_NAME), None)
        } {
            Ok(thread_loop) => thread_loop,
            Err(e) => match handle_attempt_error(
                e,
                "connect",
                "core",
                &sys,
                &mut reconnect,
                &backend_status,
                pending_failure.as_ref(),
            )? {
                RetryDecision::Retry(cause) => {
                    pending_failure = Some(cause);
                    continue 'host;
                }
                RetryDecision::BreakHost(failure) => {
                    backend_failure = Some(failure);
                    break 'host;
                }
            },
        };
        let context_props = pw::properties::properties! {
            "config.name" => "client.conf",
        };
        let context = match pw::context::ContextBox::new(thread_loop.loop_(), Some(context_props)) {
            Ok(context) => context,
            Err(e) => match handle_attempt_error(
                e,
                "connect",
                "core",
                &sys,
                &mut reconnect,
                &backend_status,
                pending_failure.as_ref(),
            )? {
                RetryDecision::Retry(cause) => {
                    pending_failure = Some(cause);
                    continue 'host;
                }
                RetryDecision::BreakHost(failure) => {
                    backend_failure = Some(failure);
                    break 'host;
                }
            },
        };
        let core = match context.connect(None) {
            Ok(core) => core,
            Err(e) => match handle_attempt_error(
                e,
                "connect",
                "core",
                &sys,
                &mut reconnect,
                &backend_status,
                pending_failure.as_ref(),
            )? {
                RetryDecision::Retry(cause) => {
                    pending_failure = Some(cause);
                    continue 'host;
                }
                RetryDecision::BreakHost(failure) => {
                    backend_failure = Some(failure);
                    break 'host;
                }
            },
        };

        let (
            capture_stream,
            capture_listener,
            playback_stream,
            playback_listener,
            initial_latency_samples,
            playback_trigger,
            mut limiter_control,
            props_guards,
        ) = match setup::create_streams(
            &core,
            bridge_ptr,
            buffer_size,
            target_cpu,
            state_ptr,
            channels_ptr,
            rate_for_param.clone(),
            rt_status.clone(),
            rec_ptr,
            parking_lot_ptr,
            parking_lot_dirty_ptr,
            recording_failed.clone(),
            backend_for_capture.clone(),
            backend_for_playback.clone(),
            &backend_status,
            &thread_loop,
            output_limit,
            playback_claim_guard.owner_id(),
        ) {
            Ok(res) => res,
            Err(e) => match handle_attempt_error(
                e,
                "stream-setup",
                "stream_setup",
                &sys,
                &mut reconnect,
                &backend_status,
                pending_failure.as_ref(),
            )? {
                RetryDecision::Retry(cause) => {
                    pending_failure = Some(cause);
                    continue 'host;
                }
                RetryDecision::BreakHost(failure) => {
                    backend_failure = Some(failure);
                    break 'host;
                }
            },
        };

        let app_state = AppState {
            capture_listener,
            capture_stream,
            playback_listener,
            playback_stream,
        };
        // SAFETY: `app_state.playback_stream` remains live and pinned inside
        // `AppState` until `armed_trigger` is dropped. That drop halts the loop and
        // disarms the slot before `app_state` is released, on normal exit and on unwind.
        let mut armed_trigger =
            unsafe { playback_trigger.arm_until(&app_state.playback_stream, &thread_loop) };
        drop(teardown_guard.take());
        sys.emit_irq_advisory(target_cpu);

        let housekeeping_for_thread_loop = cpu_receipt.housekeeping_cpus.clone();
        let thread_loop_pin = thread_loop.loop_().add_event(move || {
            let _ = rt_setup::apply_housekeeping_affinity(&housekeeping_for_thread_loop);
        });
        armed_trigger.start_loop();
        thread_loop_pin.signal();

        let initial_host_rate =
            playback::resolve_playback_sample_rate(backend_status.stream_status());
        let mut latency_tracker =
            latency::LatencyPublicationTracker::new(initial_latency_samples, initial_host_rate);
        let mut was_silent = false;
        let mut was_fading = false;
        let mut poll_state = rt_setup::PollState::with_cpu_receipt(Some(cpu_receipt.clone()));
        let mut instance_failure: Option<(&'static str, String)> = None;
        let mut panic_is_terminal = false;

        while !SHUTDOWN.load(Ordering::Acquire) {
            control::poll_recording_alert(&mut recording_alert, &recording_status);

            if let Some((stream, reason)) = backend_status.failure() {
                instance_failure = Some((stream, reason));
                break;
            }

            if observe_rt_panic(&rt_status, &backend_status) {
                // The RT hook deferred its payload; the bundle/file work runs
                // here, off the audio thread.
                super::rt_panic::flush_deferred_panic();
                panic_is_terminal = true;
                instance_failure = Some((
                    "rt_callback",
                    "panic captured in an RT callback closure (contained — ordered teardown follows)"
                        .to_owned(),
                ));
                break;
            }

            if control::note_stream_stability(&backend_status, &mut reconnect) {
                // Recovery is confirmed only after the reconnected streams
                // streamed healthily; from here the previous episode failure
                // is no longer pending.
                pending_failure = None;
            }

            run_control_housekeeping(
                &rt_status,
                &sys,
                &mut resampler_producer,
                nam_cab_source.as_ref(),
                cab_nam_producer.as_mut(),
                ir_raw_samples.as_deref(),
                ir_raw_samples_r.as_deref(),
                ir_source_rate,
                ir_level_policy,
                &mut cabsim_producer,
                &backend_status,
                buffer_size,
                &mut latency_tracker,
                &mut limiter_control,
                &thread_loop,
                &app_state,
                full_wavenet_model_l.as_deref(),
                full_wavenet_model_r.as_deref(),
                has_model_r,
                &mut slimmable_producer,
                &mut os_producer,
                model_data.as_deref(),
                &mut rebuild_failures,
                os_scratch_len,
                bridge_ptr,
                &mut was_silent,
                &mut was_fading,
                &mut poll_state,
                &mut banner_emitted,
                &banner,
                &mut gc_consumer,
                &gc_overflow,
                &mut control_parking_lot,
                &props_guards,
            );

            wakeup.wait_timeout(Duration::from_millis(100));
        }

        // A failure from a previous episode remains pending until healthy
        // streaming confirms recovery. If SHUTDOWN ended the loop before that
        // confirmation (or a new instance failure has its own cause), fold the
        // pending cause in without masking the newest failure.
        instance_failure =
            teardown::merge_pending_failure(instance_failure, pending_failure.take());

        let mut panic_is_terminal =
            teardown::observe_late_panic(&rt_status, &mut instance_failure) || panic_is_terminal;

        teardown_guard = Some(backend_status.enter_teardown());
        drop(armed_trigger);
        drop(app_state);
        drop(core);
        drop(context);
        drop(thread_loop_pin);
        drop(thread_loop);
        drop(playback_claim_guard);
        // A panic may have been deferred in the final instants before the RT
        // thread stopped; observe and flush it once more off-RT (the first
        // observe ran before `stop()`) so it is neither lost nor reported as a
        // clean exit.
        panic_is_terminal =
            teardown::observe_late_panic(&rt_status, &mut instance_failure) || panic_is_terminal;
        // A genuine stream error can also be published synchronously by
        // `pw_stream_destroy()` during stop; expected Unconnected/Paused events
        // are filtered by the teardown latch, but a real Error must be
        // reconciled into the diagnosis instead of remaining only in status.
        teardown::observe_late_backend_failure(&backend_status, &mut instance_failure);
        reset_bridge_and_drain_gc(
            &backend_status,
            bridge_ptr,
            buffer_size,
            &mut gc_consumer,
            &gc_overflow,
            &mut rt_parking_lot,
            &rt_status,
        );

        let (after_teardown, failure) = teardown::decide_after_teardown(
            instance_failure,
            panic_is_terminal,
            &mut reconnect,
            &backend_status,
        );
        match after_teardown {
            teardown::AfterTeardown::Exit => {
                backend_failure = failure;
                break 'host;
            }
            teardown::AfterTeardown::Reconnect => {
                pending_failure = failure;
                continue 'host;
            }
        }
    }

    finalize_host_shutdown(
        backend_failure,
        recording_enabled,
        recording_worker.take(),
        &backend_status,
        &rt_status,
        buffer_size,
        &sys,
        &reconnect,
        banner_emitted,
        &banner,
    )
}

fn build_reconnect_policy(fail_fast: bool, reconnect_timeout: Option<Duration>) -> ReconnectPolicy {
    if fail_fast {
        ReconnectPolicy::fail_fast()
    } else {
        match reconnect_timeout {
            Some(timeout) => ReconnectPolicy::with_backoff_timeout(timeout),
            None => ReconnectPolicy::production(),
        }
    }
}

type NamCabSource = (Vec<u8>, crate::standalone::cabinet::CabAssetKind, String);

#[expect(
    clippy::too_many_arguments,
    reason = "Bundles initial off-RT CaptureState wiring before handing raw pointers to the host loop"
)]
fn init_capture_state(
    sys: &neural_amp_modeler_rs::common::diagnostics::SystemSnapshot,
    oversample: neural_amp_modeler_rs::dsp::oversample::OversampleFactor,
    gate_config: crate::standalone::cli::GateConfig,
    gate_mode: crate::standalone::cli::GateMode,
    activation: neural_amp_modeler_rs::math::activations::ActivationPrecision,
    dc_blocker: bool,
    cabsim_partition: u32,
    ir_raw_samples: &Option<Vec<f32>>,
    ir_source_rate: u32,
    cabinet: &mut HostCabinetOptions,
    resampler_consumer: Consumer<Box<ResamplerSwapPayload>>,
    cabsim_consumer: Consumer<Box<neural_amp_modeler_rs::common::spsc::CabSimSwapPayload>>,
    slimmable_consumer: Consumer<Box<SlimModelPair>>,
    os_consumer: Consumer<Box<neural_amp_modeler_rs::dsp::oversample::OsEnginePair>>,
) -> (
    Box<CaptureState>,
    Option<rtrb::Producer<crate::standalone::cabinet::PipeCabNamPayload>>,
    Option<NamCabSource>,
    usize,
) {
    let mut rt_state = Box::new(CaptureState::init(sys, oversample, gate_config));
    rt_state.dc_blocker.set_enabled(dc_blocker);
    rt_state.configure_gate_mode(gate_mode);
    log::info!(
        "Gate topology: {} (threshold open: {}).",
        gate_mode.as_str(),
        match gate_config {
            crate::standalone::cli::GateConfig::Off => "OFF".to_string(),
            crate::standalone::cli::GateConfig::Threshold {
                threshold_open_db, ..
            } => format!("{threshold_open_db:.1} dB"),
        }
    );
    rt_state.activation = activation;
    rt_state.ir_raw_samples = ir_raw_samples.clone();
    rt_state.ir_source_rate = ir_source_rate;
    let (cab_nam_producer, cab_nam_consumer) = match cabinet.cab_nam_channels.take() {
        Some((p, c)) => (Some(p), Some(c)),
        None => (None, None),
    };
    let nam_cab_source = match cabinet.initial_nam_cab.take() {
        Some(crate::standalone::cabinet::InitialCabSetup::Nam {
            raw_bytes,
            kind,
            display_name,
            ..
        }) => {
            rt_state.has_nam_cab = true;
            Some((raw_bytes, kind, display_name))
        }
        _ => None,
    };
    rt_state.cab_nam_consumer = cab_nam_consumer;
    rt_state
        .cab_bypass
        .store(cabinet.cab_bypass, Ordering::Release);
    rt_state.cab_bypass_state = crate::standalone::cabinet::CabBypassState::new(cabinet.cab_bypass);
    rt_state.cabsim_partition_policy = cabsim_partition as usize;
    rt_state.resampler_drain = Some(super::rt_callback::resampler_swap_drain(resampler_consumer));
    rt_state.cabsim_drain = Some(super::rt_callback::cabsim_swap_drain(cabsim_consumer));
    rt_state.slimmable_drain = Some(super::rt_callback::slimmable_swap_drain(slimmable_consumer));
    rt_state.os_drain = Some(super::rt_callback::os_swap_drain(os_consumer));
    let os_scratch_len = rt_state.os_in_l.len();
    (rt_state, cab_nam_producer, nam_cab_source, os_scratch_len)
}
