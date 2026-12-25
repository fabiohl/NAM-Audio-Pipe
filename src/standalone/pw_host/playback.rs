// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! PipeWire playback stream configuration (`Stream/Output/Audio`) — reads from
//! `DspBridge` and delivers processed audio to the hardware.

use crate::standalone::colors::Colorize;
use crate::standalone::pw_host::identity;
use crate::standalone::pw_host::latency;
use crate::standalone::pw_host::output_pw::{
    SpaPodStorage, build_stereo_f32p_format_pod, check_negotiated_rate_mismatch,
    playback_dsp_cycle, reject_negotiated_format_violation, validate_audio_raw_format,
};
use crate::standalone::pw_host::props_guard::{PropsGuardState, STEREO_CHANNELS};
use crate::standalone::pw_host::rt_callback;
use crate::standalone::pw_host::{SharedBackendStatus, StreamStatusFlags, observe_stream_state};
use anyhow::Context;
use neural_amp_modeler_rs::common::spsc::RtStatusFlags;
use neural_amp_modeler_rs::dsp::limiter::{OutputLimitPolicy, OutputLimiter};
use neural_amp_modeler_rs::dsp::pipeline::{BridgeRef, DspBridgeReader};

use pipewire as pw;
use pw::properties::properties;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Resolves the playback stream's limiter rate from the negotiated playback
/// format, falling back to the last known stream rate and finally 48 kHz only
/// before any negotiation has been observed.
pub(crate) fn resolve_playback_sample_rate(stream_status: &StreamStatusFlags) -> u32 {
    let playback = stream_status
        .playback_negotiated_rate
        .load(Ordering::Acquire);
    if playback != 0 {
        return playback;
    }
    let last_known = stream_status.last_known_rate.load(Ordering::Acquire);
    if last_known != 0 { last_known } else { 48_000 }
}

/// Off-RT owner of the playback output-limiter swap channels.
///
/// The RT playback callback owns the active [`OutputLimiter`]. When the
/// negotiated playback rate changes, the control loop builds a replacement
/// limiter off-RT and publishes it through the install ring; the RT callback
/// swaps it in place and returns the retired limiter through the reclaim ring
/// for off-RT destruction (zero allocation/drop on the audio thread).
pub(crate) struct PlaybackLimiterControl {
    install: rtrb::Producer<Box<OutputLimiter>>,
    retired: rtrb::Consumer<Box<OutputLimiter>>,
    prepared_rate: u32,
    policy: OutputLimitPolicy,
}

impl PlaybackLimiterControl {
    pub(crate) fn new(
        install: rtrb::Producer<Box<OutputLimiter>>,
        retired: rtrb::Consumer<Box<OutputLimiter>>,
        initial_rate: u32,
        policy: OutputLimitPolicy,
    ) -> Self {
        Self {
            install,
            retired,
            prepared_rate: initial_rate.max(1),
            policy,
        }
    }

    /// Drains retired limiters off-RT and prepares a replacement when the
    /// effective playback rate differs from the installed/prepared one.
    ///
    /// Preparing only queues the limiter: the latency it implies is published by
    /// the RT swap (`StreamStatusFlags::publish_applied_limiter`), never here.
    pub(crate) fn sync_for_rate(&mut self, sample_rate: u32) {
        self.drain_retired();
        let target = sample_rate.max(1);
        if target != self.prepared_rate && !self.install.is_full() {
            let limiter = OutputLimiter::with_policy(target, self.policy);
            let latency = limiter.latency_samples();
            if self.install.push(Box::new(limiter)).is_ok() {
                log::info!(
                    "Output limiter prepared off-RT for {target} Hz (policy={}, latency={} samples)",
                    self.policy.as_str(),
                    latency
                );
                self.prepared_rate = target;
            }
        }
    }

    pub(crate) fn drain_retired(&mut self) {
        while let Ok(retired) = self.retired.pop() {
            drop(retired);
        }
    }
}

/// Holds a retired heap allocation on the RT thread without emitting drop glue
/// on assignment.
///
/// `Option<ManuallyDrop<Box<T>>>` has `needs_drop == false`, so parking a value
/// in an empty slot cannot compile to a `free` call inside the audio callback
/// (unlike `Option<Box<T>>`, where rustc/LLVM can retain conditional drop glue
/// across opaque SPSC ring operations). The inner allocation is freed strictly
/// off-RT when this slot is dropped during stream teardown.
struct OffRtBoxSlot<T>(Option<core::mem::ManuallyDrop<Box<T>>>);

impl<T> OffRtBoxSlot<T> {
    const fn empty() -> Self {
        Self(None)
    }

    #[cfg(test)]
    fn is_none(&self) -> bool {
        self.0.is_none()
    }

    fn take(&mut self) -> Option<Box<T>> {
        self.0.take().map(core::mem::ManuallyDrop::into_inner)
    }

    /// Parks `value` in an empty slot with zero drop glue on the caller path.
    ///
    /// Callers must guarantee the slot is empty; if misused while occupied, the
    /// prior allocation is intentionally leaked off the RT thread rather than
    /// freed on the audio thread.
    fn store_assuming_empty(&mut self, value: Box<T>) {
        debug_assert!(self.0.is_none(), "OffRtBoxSlot overwritten while occupied");
        self.0 = Some(core::mem::ManuallyDrop::new(value));
    }
}

impl<T> Drop for OffRtBoxSlot<T> {
    fn drop(&mut self) {
        if let Some(boxed) = self.0.take() {
            drop(core::mem::ManuallyDrop::into_inner(boxed));
        }
    }
}

/// Installs a limiter prepared off-RT, retiring the previous one without
/// dropping any heap allocation on the audio thread. Returns `true` when a new
/// limiter became the active one.
#[inline(always)]
fn try_install_prepared_limiter(
    current: &mut OutputLimiter,
    install: &mut rtrb::Consumer<Box<OutputLimiter>>,
    retired: &mut rtrb::Producer<Box<OutputLimiter>>,
    pending_retire: &mut OffRtBoxSlot<OutputLimiter>,
) -> bool {
    if let Some(old) = pending_retire.take() {
        match retired.push(old) {
            Ok(()) => {}
            Err(rtrb::PushError::Full(old)) => {
                pending_retire.store_assuming_empty(old);
                return false;
            }
        }
    }
    if retired.is_full() {
        return false;
    }
    let Ok(mut incoming) = install.pop() else {
        return false;
    };
    core::mem::swap(current, incoming.as_mut());
    if let Err(rtrb::PushError::Full(old)) = retired.push(incoming) {
        pending_retire.store_assuming_empty(old);
    }
    true
}

/// Records whether the playback callback runs off the capture-marked RT thread,
/// and grants the playback RT role to a divergent thread.
///
/// A divergent thread (anything but the capture RT thread) is counted on every
/// quantum and, when no other live thread holds it, receives the playback role:
/// its RT events use the playback seat's own log ring, while deferred panics
/// share the single first-panic-wins slot with capture (no allocation on RT).
/// The thread is still not promoted to SCHED_FIFO here. Steady-state cost: TLS reads and one `Relaxed` increment on
/// divergence; the claim CAS runs only on a thread that lacks any role.
#[inline]
pub(crate) fn observe_playback_thread(
    stream_status: &super::StreamStatusFlags,
    playback_owner_id: u64,
) {
    stream_status.note_playback_thread_divergence(
        crate::standalone::rt_setup::rt_log_mark::rt_is_current_thread_capture(),
    );
    let _ = crate::standalone::rt_setup::rt_log_mark::rt_mark_playback_thread(playback_owner_id);
}

/// Handles playback stream state changes — feeds the backend state machine.
///
/// Mirrors the capture `state_changed_handler`: a fatal `StreamState::Error` or
/// a post-streaming `StreamState::Unconnected` (daemon crash/restart) marks the
/// backend `Failed` through the canonical [`observe_stream_state`] mapping, so
/// the main control loop tears the host down observably.
///
/// Note: this handler executes on the PipeWire `ThreadLoop` thread (cold
/// path), never on the RT data thread that runs `playback_dsp_cycle`.
pub fn playback_state_changed_handler(
    old: pw::stream::StreamState,
    new: pw::stream::StreamState,
    backend: &SharedBackendStatus,
) {
    // Re-arm the bring-up window on every fresh entry into
    // `Streaming` so bridge drops during the startup ramp are attributed to
    // the pre-roll ramp, not to clock drift.
    if matches!(new, pw::stream::StreamState::Streaming)
        && !matches!(old, pw::stream::StreamState::Streaming)
    {
        backend.stream_status().reset_playback_quantums();
    }
    observe_stream_state("playback", old, new, backend);
}

/// Handles playback stream `param_changed` events (format negotiation).
///
/// Enforces the strict SPA format contract through the
/// canonical [`validate_audio_raw_format`] gate: only `F32P` planar stereo is
/// accepted. A diverging renegotiation (mono, interleaved, S16, surround) is
/// rejected fail-closed — `RT_STATUS_HOST_CONTRACT_VIOLATION` is raised on
/// `rt_status`, the structured diagnostic is emitted and the backend is marked
/// `BackendState::Degraded` (audio muted), so the backend state machine
/// observes the degraded state. A subsequent valid renegotiation restores the
/// backend to `Running`.
///
/// On a valid renegotiation the negotiated rate is recorded and compared
/// against the capture stream's negotiated rate; a discrepancy is surfaced as
/// a warning ("Sample Rate Synchronization").
///
/// Note: this handler executes on the PipeWire `ThreadLoop` thread (cold
/// path), never on the RT data thread that runs `playback_dsp_cycle`.
pub fn playback_param_changed_handler(
    stream: &pw::stream::Stream,
    _user_data: &mut (),
    id: u32,
    param: Option<&pw::spa::pod::Pod>,
    rt_status: &RtStatusFlags,
    backend: &SharedBackendStatus,
    props_guard: &mut PropsGuardState,
) {
    let Some(param) = param else { return };
    if id == pw::spa::param::ParamType::Props.as_raw() {
        crate::standalone::pw_host::props_guard::enforce_unity_props_if_deviated(
            stream,
            "playback",
            param,
            props_guard,
            STEREO_CHANNELS,
        );
        return;
    }
    if id != pw::spa::param::ParamType::Format.as_raw() {
        return;
    }

    match validate_audio_raw_format(param) {
        Ok(rate) => {
            backend
                .stream_status()
                .playback_negotiated_rate
                .store(rate, Ordering::Release);
            backend.mark_format_ok("playback");
            check_negotiated_rate_mismatch(backend.stream_status());
            backend.notify_wakeup();
        }
        Err(violation) => {
            let violation_msg = violation.to_string();
            reject_negotiated_format_violation(
                rt_status,
                backend.stream_status(),
                "playback",
                violation,
            );
            backend.mark_degraded(format!(
                "SPA format contract violated on the playback stream: {violation_msg}"
            ));
        }
    }
}

/// Assembles PipeWire property attributes for the playback stream node.
pub(crate) fn create_playback_properties(
    buffer_size: u32,
    latency_str: &str,
) -> pw::properties::PropertiesBox {
    let mut playback_props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::MEDIA_ROLE => "DSP",
        *pw::keys::MEDIA_CLASS => "Stream/Output/Audio",
        *pw::keys::NODE_NAME => identity::PW_PLAYBACK_NODE_NAME,
        *pw::keys::NODE_DESCRIPTION => identity::PW_PLAYBACK_NODE_DESC,
        "audio.position" => "FL,FR",
        "node.group" => identity::PW_NODE_GROUP,
        "node.link-group" => identity::PW_LINK_GROUP,
    };

    if buffer_size > 0 {
        // PipeWire `node.latency` property contract:
        // Expressed as a rational fraction ("quantum/rate", e.g. "128/48000").
        // PipeWire treats this as a requested duration in seconds: tau = quantum / rate.
        // When connecting to a graph running at a different rate R, PipeWire dynamically
        // reschedules the quantum to round(tau * R). Thus "{buffer_size}/48000" requests
        // exactly `buffer_size` frames of latency at 48kHz, dynamically rescaled by PipeWire.
        playback_props.insert("node.latency", latency_str);
    }

    crate::standalone::pw_host::props_guard::apply_internal_volume_lock_properties(
        &mut playback_props,
    );

    playback_props
}

/// Configures the playback stream and its RT listener.
///
/// The `process()` closure reads from `DspBridge` (filled by the capture stream)
/// and delivers to hardware via `playback_dsp_cycle`.
#[expect(
    clippy::too_many_arguments,
    reason = "PipeWire stream setup wires explicit host handles without a throwaway context struct"
)]
pub fn setup_playback_stream<'c>(
    core: &'c pw::core::Core,
    bridge_ptr: BridgeRef,
    buffer_size: u32,
    initial_latency_samples: u32,
    latency_str: &str,
    rt_status: Arc<RtStatusFlags>,
    backend_status: Arc<SharedBackendStatus>,
    output_limit: crate::standalone::cli_domain::OutputLimitPolicy,
    playback_owner_id: u64,
) -> anyhow::Result<(
    pw::stream::StreamBox<'c>,
    pw::stream::StreamListener<()>,
    PlaybackLimiterControl,
)> {
    // SAFETY: the PipeWire playback callback is the sole SPSC consumer on `bridge_ptr`.
    let bridge_ptr_playback = unsafe { DspBridgeReader::from_ref(bridge_ptr) }
        .context("BridgeRef cannot be null when setting up playback stream")?;
    let rt_status_playback = rt_status;
    let stream_status_playback = backend_status.stream_status().clone();

    let playback_props = create_playback_properties(buffer_size, latency_str);

    let playback_stream =
        pw::stream::StreamBox::new(core, identity::PW_PLAYBACK_STREAM_NAME, playback_props)?;

    let mut last_bridge_gen: u64 = 0;
    let mut pb_callback_count: u32 = 0;
    // Engine output limiter lives on the playback thread only; recording is
    // tapped upstream in the capture stream, so `--record` stays raw.
    let initial_limiter_rate = resolve_playback_sample_rate(&stream_status_playback);
    let initial_limiter = OutputLimiter::with_policy(initial_limiter_rate, output_limit);
    let initial_limiter_latency = initial_limiter.latency_samples();
    stream_status_playback.publish_applied_limiter(initial_limiter_rate, initial_limiter_latency);
    let (limiter_install_prod, mut limiter_install_cons) =
        rtrb::RingBuffer::<Box<OutputLimiter>>::new(2);
    let (mut limiter_retired_prod, limiter_retired_cons) =
        rtrb::RingBuffer::<Box<OutputLimiter>>::new(2);
    let limiter_control = PlaybackLimiterControl::new(
        limiter_install_prod,
        limiter_retired_cons,
        initial_limiter_rate,
        output_limit,
    );
    let mut output_limiter = initial_limiter;
    let mut pending_limiter_retire = OffRtBoxSlot::<OutputLimiter>::empty();

    let rt_status_for_params = rt_status_playback.clone();
    let backend_for_state = backend_status.clone();
    let backend_for_params = backend_status;
    let mut props_guard = PropsGuardState::default();

    let playback_listener = playback_stream
        .add_local_listener::<()>()
        .state_changed(move |_stream, _user_data, old, new| {
            playback_state_changed_handler(old, new, &backend_for_state)
        })
        .param_changed(move |stream, user_data, id, param| {
            playback_param_changed_handler(
                stream,
                user_data,
                id,
                param,
                &rt_status_for_params,
                &backend_for_params,
                &mut props_guard,
            )
        })
        .process(move |stream: &pw::stream::Stream, _info| {
            // Contain RT-callback panics here — they never
            // reach the `pipewire` crate's `extern "C"` trampoline (which would
            // `abort`); the fatal `RT_STATUS_PANIC_CAPTURED` latch drives the
            // ordered teardown from the main control loop.
            rt_callback::run_rt_callback_body(
                &rt_status_playback,
                std::panic::AssertUnwindSafe(|| {
                    observe_playback_thread(&stream_status_playback, playback_owner_id);
                    if (pb_callback_count & 0x3F) == 0
                        && let Ok(pw_time) = stream.time()
                    {
                        stream_status_playback
                            .playback_host_now
                            .store(pw_time.now(), Ordering::Relaxed);
                        stream_status_playback
                            .playback_host_ticks
                            .store(pw_time.ticks(), Ordering::Relaxed);
                        stream_status_playback
                            .playback_host_delay
                            .store(pw_time.delay(), Ordering::Relaxed);
                    }
                    pb_callback_count = pb_callback_count.wrapping_add(1);
                    // Quantum counter for the bring-up window.
                    // Saturate at the window size (no wrap) so a long-running
                    // stream can never re-open the suppression window; the
                    // counter is reset to 0 by the state handler on entering
                    // `Streaming`.
                    stream_status_playback.bump_playback_quantums(
                        crate::standalone::pw_host::PLAYBACK_BRINGUP_QUANTUMS,
                    );

                    if try_install_prepared_limiter(
                        &mut output_limiter,
                        &mut limiter_install_cons,
                        &mut limiter_retired_prod,
                        &mut pending_limiter_retire,
                    ) {
                        stream_status_playback.publish_applied_limiter(
                            output_limiter.sample_rate(),
                            output_limiter.latency_samples(),
                        );
                    }
                    playback_dsp_cycle(
                        stream,
                        &bridge_ptr_playback,
                        &mut last_bridge_gen,
                        &rt_status_playback,
                        &stream_status_playback,
                        pb_callback_count,
                        &mut output_limiter,
                    );
                }),
            );
        })
        .register()?;

    let mut playback_format_storage = SpaPodStorage::new();
    // Canonical stereo F32P pod with explicit FL/FR positions, shared with the
    // capture stream: an anonymous stereo pod would let a strict PipeWire graph
    // echo [0, 0] positions and trip the host's own E2304 contract validator.
    let playback_format_pod = build_stereo_f32p_format_pod(&mut playback_format_storage)?;

    let mut proc_storage = SpaPodStorage::new();
    let mut lat_storage = SpaPodStorage::new();
    // SAFETY: `proc_storage` and `lat_storage` remain valid and unmodified for the duration
    // of the synchronous `connect` call below.
    let proc_pod =
        unsafe { latency::build_process_latency_pod(initial_latency_samples, &mut proc_storage)? };
    // SAFETY: `lat_storage` remains valid and unmodified for the duration of the
    // synchronous `connect` call below (same contract as `proc_storage`).
    let lat_pod = unsafe {
        latency::build_latency_pod(
            pw::spa::sys::SPA_DIRECTION_OUTPUT,
            initial_latency_samples,
            &mut lat_storage,
        )?
    };

    playback_stream.connect(
        pw::spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::AUTOCONNECT
            | pw::stream::StreamFlags::MAP_BUFFERS
            | pw::stream::StreamFlags::RT_PROCESS
            | pw::stream::StreamFlags::TRIGGER,
        &mut [playback_format_pod, proc_pod, lat_pod],
    )?;

    crate::standalone::pw_host::props_guard::enforce_unity_controls(
        &playback_stream,
        "playback",
        2,
    );

    log::info!(
        "{} Playback stream connected to PipeWire (Stream/Output/Audio, F32P Planar Stereo).",
        "🔊".bright_blue()
    );

    Ok((playback_stream, playback_listener, limiter_control))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::standalone::rt_setup::rt_log_mark::{
        PLAYBACK_CLAIM_TEST_LOCK, PlaybackClaimReleaseGuard, next_playback_owner_id,
        rt_is_current_thread_playback,
    };
    use crate::standalone::rt_setup::{rt_mark_current_thread, rt_unmark_current_thread};
    use std::sync::Arc;

    #[test]
    fn playback_properties_isolate_volume_and_role() {
        pw::init();
        let props = create_playback_properties(256, "256/48000");
        assert_eq!(props.get(&pw::keys::MEDIA_TYPE), Some("Audio"));
        assert_eq!(props.get(&pw::keys::MEDIA_CATEGORY), Some("Playback"));
        assert_eq!(props.get(&pw::keys::MEDIA_ROLE), Some("DSP"));
        assert_eq!(
            props.get(&pw::keys::MEDIA_CLASS),
            Some("Stream/Output/Audio")
        );
        assert_eq!(props.get("node.latency"), Some("256/48000"));
        assert_eq!(props.get("channelmix.lock-volumes"), Some("true"));
        assert_eq!(props.get("state.restore-props"), Some("false"));
        assert_eq!(props.get("state.default-volume"), Some("1.0"));

        let zero_props = create_playback_properties(0, "0/48000");
        assert_eq!(zero_props.get("node.latency"), None);
        assert_eq!(zero_props.get("channelmix.lock-volumes"), Some("true"));
    }

    #[test]
    fn unmarked_playback_thread_counts_divergence() {
        let _claim_guard = PLAYBACK_CLAIM_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let owner_id = next_playback_owner_id();
        let _release = PlaybackClaimReleaseGuard(owner_id);
        let status = Arc::new(super::super::StreamStatusFlags::new());
        let worker_status = Arc::clone(&status);
        let handle = std::thread::spawn(move || {
            rt_unmark_current_thread();
            for _ in 0..5 {
                observe_playback_thread(&worker_status, owner_id);
            }
        });
        handle.join().unwrap_or_else(|_| panic!("worker panicked"));
        assert_eq!(
            status.playback_thread_divergence.load(Ordering::Relaxed),
            5,
            "an unmarked playback thread must be counted on every quantum"
        );
    }

    #[test]
    fn divergent_playback_thread_takes_playback_role_and_keeps_counting() {
        let _claim_guard = PLAYBACK_CLAIM_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let owner_id = next_playback_owner_id();
        let _release = PlaybackClaimReleaseGuard(owner_id);
        let status = Arc::new(super::super::StreamStatusFlags::new());
        let worker_status = Arc::clone(&status);
        let handle = std::thread::spawn(move || {
            rt_unmark_current_thread();
            for _ in 0..5 {
                observe_playback_thread(&worker_status, owner_id);
            }
            assert!(
                rt_is_current_thread_playback(),
                "the first divergent playback thread must hold the playback role"
            );
        });
        handle.join().unwrap_or_else(|_| panic!("worker panicked"));
        assert_eq!(
            status.playback_thread_divergence.load(Ordering::Relaxed),
            5,
            "the playback role must not stop divergence telemetry"
        );
    }

    #[test]
    fn playback_on_the_marked_rt_thread_is_not_divergent() {
        let _claim_guard = PLAYBACK_CLAIM_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let owner_id = next_playback_owner_id();
        let status = Arc::new(super::super::StreamStatusFlags::new());
        let worker_status = Arc::clone(&status);
        let handle = std::thread::spawn(move || {
            rt_mark_current_thread();
            for _ in 0..5 {
                observe_playback_thread(&worker_status, owner_id);
            }
            assert!(!rt_is_current_thread_playback());
            rt_unmark_current_thread();
        });
        handle.join().unwrap_or_else(|_| panic!("worker panicked"));
        assert_eq!(
            status.playback_thread_divergence.load(Ordering::Relaxed),
            0,
            "the marked capture data thread must not report divergence"
        );
    }
    #[test]
    fn limiter_rate_resolution_prefers_negotiated_then_last_known_then_fallback() {
        let ss = super::super::StreamStatusFlags::default();
        ss.playback_negotiated_rate.store(0, Ordering::Release);
        ss.last_known_rate.store(0, Ordering::Release);
        assert_eq!(resolve_playback_sample_rate(&ss), 48_000);
        ss.last_known_rate.store(44_100, Ordering::Release);
        assert_eq!(resolve_playback_sample_rate(&ss), 44_100);
        ss.playback_negotiated_rate.store(96_000, Ordering::Release);
        assert_eq!(resolve_playback_sample_rate(&ss), 96_000);
    }

    #[test]
    fn limiter_swap_prepares_off_rt_and_updates_latency_on_rate_change() {
        let (install_prod, mut install_cons) = rtrb::RingBuffer::<Box<OutputLimiter>>::new(2);
        let (mut retired_prod, retired_cons) = rtrb::RingBuffer::<Box<OutputLimiter>>::new(2);
        let initial_rate = 44_100;
        let initial_latency =
            OutputLimiter::with_policy(initial_rate, OutputLimitPolicy::TruePeak).latency_samples();
        let mut control = PlaybackLimiterControl::new(
            install_prod,
            retired_cons,
            initial_rate,
            OutputLimitPolicy::TruePeak,
        );
        let mut current = OutputLimiter::with_policy(initial_rate, OutputLimitPolicy::TruePeak);
        let mut pending_retire = OffRtBoxSlot::empty();

        control.sync_for_rate(initial_rate);
        assert!(
            install_cons.is_empty(),
            "same rate must not allocate a swap"
        );

        control.sync_for_rate(48_000);
        let expected_48 =
            OutputLimiter::with_policy(48_000, OutputLimitPolicy::TruePeak).latency_samples();
        assert_ne!(expected_48, initial_latency);
        assert_eq!(
            install_cons.slots(),
            1,
            "a prepared limiter waits in the install ring until the RT swap"
        );
        assert_eq!(current.latency_samples(), initial_latency);
        assert!(try_install_prepared_limiter(
            &mut current,
            &mut install_cons,
            &mut retired_prod,
            &mut pending_retire,
        ));
        assert_eq!(current.latency_samples(), expected_48);
        let retired = control.retired.pop().expect("old limiter returned off-RT");
        assert_eq!(retired.latency_samples(), initial_latency);
        drop(retired);
        control.drain_retired();

        control.sync_for_rate(96_000);
        assert!(try_install_prepared_limiter(
            &mut current,
            &mut install_cons,
            &mut retired_prod,
            &mut pending_retire,
        ));
        let latency_96 =
            OutputLimiter::with_policy(96_000, OutputLimitPolicy::TruePeak).latency_samples();
        assert_eq!(current.latency_samples(), latency_96);
        assert!(pending_retire.is_none());
        let retired_48 = control
            .retired
            .pop()
            .expect("48 kHz limiter retired off-RT");
        assert_eq!(retired_48.latency_samples(), expected_48);
    }

    #[test]
    fn off_rt_box_slot_drops_inner_on_teardown_and_blocks_swap_when_retired_full() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        {
            let mut slot = OffRtBoxSlot::empty();
            assert!(!core::mem::needs_drop::<
                Option<core::mem::ManuallyDrop<Box<OutputLimiter>>>,
            >());
            slot.store_assuming_empty(Box::new(DropFlag(Arc::clone(&dropped))));
            assert!(!dropped.load(Ordering::Acquire));
        }
        assert!(
            dropped.load(Ordering::Acquire),
            "OffRtBoxSlot must free its inner box on off-RT teardown"
        );

        let (mut install_prod, mut install_cons) = rtrb::RingBuffer::<Box<OutputLimiter>>::new(1);
        let (mut retired_prod, mut retired_cons) = rtrb::RingBuffer::<Box<OutputLimiter>>::new(1);
        let mut current = OutputLimiter::with_policy(44_100, OutputLimitPolicy::TruePeak);
        let latency_44 = current.latency_samples();
        let mut pending_retire = OffRtBoxSlot::empty();

        // Fill retired ring and park one pending limiter: subsequent swaps must fail-closed.
        retired_prod
            .push(Box::new(OutputLimiter::with_policy(
                48_000,
                OutputLimitPolicy::TruePeak,
            )))
            .expect("retired ring accepts first element");
        pending_retire.store_assuming_empty(Box::new(OutputLimiter::with_policy(
            96_000,
            OutputLimitPolicy::TruePeak,
        )));
        install_prod
            .push(Box::new(OutputLimiter::with_policy(
                48_000,
                OutputLimitPolicy::TruePeak,
            )))
            .expect("install ring accepts candidate");

        assert!(!try_install_prepared_limiter(
            &mut current,
            &mut install_cons,
            &mut retired_prod,
            &mut pending_retire,
        ));
        assert_eq!(current.latency_samples(), latency_44);
        assert!(!pending_retire.is_none());

        // Drain retired ring: pending limiter flushes first without overwriting current.
        drop(retired_cons.pop().expect("pop pre-filled element"));
        assert!(!try_install_prepared_limiter(
            &mut current,
            &mut install_cons,
            &mut retired_prod,
            &mut pending_retire,
        ));
        assert!(pending_retire.is_none());
        let flushed = retired_cons.pop().expect("pending limiter flushed");
        assert_eq!(flushed.sample_rate(), 96_000);
    }
}
