// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! PipeWire stream volume isolation and external `Props` unity-gain guard.
//!
//! Volume and dynamics control in NAM-Audio-Pipe belong strictly to the internal
//! DSP pipeline (`--input-gain`, `--output-gain`, `--output-limit`). If PipeWire,
//! WirePlumber state restoration, or a desktop mixer attenuates/mutes either
//! `NAM-Audio-Pipe-input` or `NAM-Audio-Pipe-playback` via `SPA_PARAM_Props`
//! (e.g. `Props.volume = 0.0` even while `channelVolumes = [1.0, 1.0]`),
//! `libspa-audioconvert` silently scales or zeros the audio stream outside our DSP.
//!
//! Defense-in-depth across two layers:
//! 1. Stream properties lock `channelmix.lock-volumes = true` and disable
//!    WirePlumber `state.restore-props` (with `state.default-volume = 1.0`).
//! 2. `param_changed(ParamType::Props)` inspects incoming `Props` PODs on the
//!    non-RT `ThreadLoop` thread and restores only the deviated controls via
//!    `pw_stream_set_control`, guarded by a per-stream re-entrancy breaker so
//!    a resisting external client cannot trap the host in a restore loop.

use pipewire as pw;
use std::fmt;
use std::time::{Duration, Instant};

const UNITY_TOLERANCE: f32 = 1e-5;
const MAX_LOCKED_CHANNELS: usize = 64;

/// Channel count of the only format accepted by the SPA contract (`F32P` stereo).
pub(crate) const STEREO_CHANNELS: usize = 2;

/// Window within which restores are counted as one re-entrant burst.
const BURST_WINDOW: Duration = Duration::from_millis(500);
/// Restores permitted inside one burst window before the breaker opens.
const MAX_BURST_RESTORES: u8 = 8;
/// Suppression period after the breaker opens, ended earlier by a stable `Props`.
const BREAKER_COOLDOWN: Duration = Duration::from_secs(2);
/// Maximum off-RT cooldown retries before waiting for external state to stabilize.
const MAX_COOLDOWN_RETRIES: u8 = 3;

/// Applies PipeWire and WirePlumber properties that isolate a DSP stream from
/// external volume/mute adjustments and session-manager prop restoration.
pub(crate) fn apply_internal_volume_lock_properties(props: &mut pw::properties::PropertiesBox) {
    props.insert("channelmix.lock-volumes", "true");
    props.insert("state.restore-props", "false");
    props.insert("state.default-volume", "1.0");
}

/// Detected deviation from unity unmuted gain in a `SPA_PARAM_Props` POD.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PropsDeviation {
    pub(crate) volume: Option<f32>,
    pub(crate) mute: Option<bool>,
    pub(crate) soft_mute: Option<bool>,
    pub(crate) channel_volumes_len: usize,
    pub(crate) soft_volumes_len: usize,
}

impl fmt::Display for PropsDeviation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        let mut sep = |f: &mut fmt::Formatter<'_>| -> fmt::Result {
            if first {
                first = false;
                Ok(())
            } else {
                f.write_str(", ")
            }
        };
        if let Some(v) = self.volume {
            sep(f)?;
            write!(f, "volume={v:.3}")?;
        }
        if let Some(m) = self.mute {
            sep(f)?;
            write!(f, "mute={m}")?;
        }
        if let Some(m) = self.soft_mute {
            sep(f)?;
            write!(f, "softMute={m}")?;
        }
        if self.channel_volumes_len > 0 {
            sep(f)?;
            write!(f, "channelVolumes!=1.0 (ch={})", self.channel_volumes_len)?;
        }
        if self.soft_volumes_len > 0 {
            sep(f)?;
            write!(f, "softVolumes!=1.0 (ch={})", self.soft_volumes_len)?;
        }
        Ok(())
    }
}

#[inline]
fn is_non_unity(v: f32) -> bool {
    !v.is_finite() || (v - 1.0).abs() > UNITY_TOLERANCE
}

/// Inspects a `SPA_PARAM_Props` POD and returns `Some(PropsDeviation)` if any
/// volume or mute control diverges from unity unmuted gain.
pub(crate) fn detect_props_deviation(param: &pw::spa::pod::Pod) -> Option<PropsDeviation> {
    use pw::spa::pod::{Value, ValueArray, deserialize::PodDeserializer};

    let (_, value) = PodDeserializer::deserialize_from::<Value>(param.as_bytes()).ok()?;
    let Value::Object(obj) = value else {
        return None;
    };

    let mut deviation = PropsDeviation {
        volume: None,
        mute: None,
        soft_mute: None,
        channel_volumes_len: 0,
        soft_volumes_len: 0,
    };

    for prop in obj.properties {
        match prop.key {
            pw::spa::sys::SPA_PROP_volume => {
                if let Value::Float(v) = prop.value
                    && is_non_unity(v)
                {
                    deviation.volume = Some(v);
                }
            }
            pw::spa::sys::SPA_PROP_mute => {
                if let Value::Bool(true) = prop.value {
                    deviation.mute = Some(true);
                }
            }
            pw::spa::sys::SPA_PROP_softMute => {
                if let Value::Bool(true) = prop.value {
                    deviation.soft_mute = Some(true);
                }
            }
            pw::spa::sys::SPA_PROP_channelVolumes => {
                if let Value::ValueArray(ValueArray::Float(vols)) = prop.value
                    && vols.iter().any(|&v| is_non_unity(v))
                {
                    deviation.channel_volumes_len = vols.len();
                }
            }
            pw::spa::sys::SPA_PROP_softVolumes => {
                if let Value::ValueArray(ValueArray::Float(vols)) = prop.value
                    && vols.iter().any(|&v| is_non_unity(v))
                {
                    deviation.soft_volumes_len = vols.len();
                }
            }
            _ => {}
        }
    }

    let deviated = deviation.volume.is_some()
        || deviation.mute.is_some()
        || deviation.soft_mute.is_some()
        || deviation.channel_volumes_len > 0
        || deviation.soft_volumes_len > 0;
    deviated.then_some(deviation)
}

/// Controls that must be restored for a given deviation, with the channel count
/// that applies to the per-channel arrays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RestorePlan {
    pub(crate) volume: bool,
    pub(crate) mute: bool,
    pub(crate) soft_mute: bool,
    pub(crate) channel_volumes: Option<usize>,
    pub(crate) soft_volumes: Option<usize>,
}

impl RestorePlan {
    pub(crate) fn for_deviation(deviation: &PropsDeviation, negotiated_channels: usize) -> Self {
        let channels = negotiated_channels
            .max(deviation.channel_volumes_len)
            .max(deviation.soft_volumes_len)
            .clamp(1, MAX_LOCKED_CHANNELS);
        Self {
            volume: deviation.volume.is_some(),
            mute: deviation.mute.is_some(),
            soft_mute: deviation.soft_mute.is_some(),
            channel_volumes: (deviation.channel_volumes_len > 0).then_some(channels),
            soft_volumes: (deviation.soft_volumes_len > 0).then_some(channels),
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        self.volume |= other.volume;
        self.mute |= other.mute;
        self.soft_mute |= other.soft_mute;
        self.channel_volumes = match (self.channel_volumes, other.channel_volumes) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.soft_volumes = match (self.soft_volumes, other.soft_volumes) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
    }
}

/// Action returned by the off-RT cooldown retry poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryAction {
    None,
    Restore(RestorePlan),
    Exhausted,
}

/// Outcome of the re-entrancy breaker for one deviated `Props` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuardDecision {
    Restore,
    Suppressed,
    Tripped,
}

/// Per-stream re-entrancy breaker for external `Props` restoration.
///
/// Lives on the non-RT `ThreadLoop` thread next to the stream listener. Every
/// restore we issue can produce another `param_changed(Props)`; an external
/// client that keeps re-attenuating the stream turns this into a burst. After
/// [`MAX_BURST_RESTORES`] restores inside [`BURST_WINDOW`] the breaker opens
/// for [`BREAKER_COOLDOWN`], or until a stable `Props` arrives, so the host
/// neither loops indefinitely nor floods the log.
#[derive(Debug, Default)]
pub(crate) struct PropsGuardState {
    burst_started_at: Option<Instant>,
    consecutive_restores: u8,
    breaker_open_until: Option<Instant>,
    pending_retry: Option<RestorePlan>,
    retry_attempts: u8,
    retry_exhausted_logged: bool,
}

impl PropsGuardState {
    pub(crate) fn on_deviation(&mut self, now: Instant) -> GuardDecision {
        if let Some(until) = self.breaker_open_until {
            if now < until {
                return GuardDecision::Suppressed;
            }
            self.reset();
        }
        let window_expired = self
            .burst_started_at
            .is_none_or(|start| now.saturating_duration_since(start) >= BURST_WINDOW);
        if window_expired {
            self.burst_started_at = Some(now);
            self.consecutive_restores = 0;
        }
        if self.consecutive_restores >= MAX_BURST_RESTORES {
            self.breaker_open_until = Some(now + BREAKER_COOLDOWN);
            return GuardDecision::Tripped;
        }
        self.consecutive_restores += 1;
        GuardDecision::Restore
    }

    pub(crate) fn record_pending_retry(&mut self, plan: RestorePlan) {
        if self.retry_exhausted_logged {
            return;
        }
        match &mut self.pending_retry {
            Some(existing) => existing.merge(plan),
            None => self.pending_retry = Some(plan),
        }
    }

    pub(crate) fn has_due_retry(&self, now: Instant) -> bool {
        self.breaker_open_until.is_some_and(|until| now >= until)
            && self.pending_retry.is_some()
            && !self.retry_exhausted_logged
    }

    pub(crate) fn take_due_retry(&mut self, now: Instant) -> RetryAction {
        if !self.has_due_retry(now) {
            return RetryAction::None;
        }
        let Some(plan) = self.pending_retry.take() else {
            return RetryAction::None;
        };
        if self.retry_attempts < MAX_COOLDOWN_RETRIES {
            self.retry_attempts += 1;
            self.breaker_open_until = Some(now + BREAKER_COOLDOWN);
            RetryAction::Restore(plan)
        } else {
            self.retry_exhausted_logged = true;
            RetryAction::Exhausted
        }
    }

    pub(crate) fn on_stable(&mut self) {
        if self.breaker_open_until.is_some() || self.pending_retry.is_some() {
            self.reset();
        }
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Pair of shared off-RT `PropsGuardState` handles coupled to one stream instance.
pub(crate) struct PropsGuardPair {
    pub(crate) capture: std::sync::Arc<std::sync::Mutex<PropsGuardState>>,
    pub(crate) playback: std::sync::Arc<std::sync::Mutex<PropsGuardState>>,
}

fn set_unity_control(stream: &pw::stream::Stream, stream_name: &str, prop_id: u32, values: &[f32]) {
    if let Err(err) = stream.set_control(prop_id, values) {
        log::debug!("Failed to enforce unity control {prop_id:#x} on {stream_name} stream: {err}");
    }
}

/// Resets PipeWire stream volume and mute controls to unity unmuted (`1.0`, `false`).
///
/// Must be called outside the RT `process()` callback (on setup or `ThreadLoop`
/// `param_changed`). Errors are logged at debug level so transient teardown states
/// never panic or fail the host.
pub(crate) fn enforce_unity_controls(
    stream: &pw::stream::Stream,
    stream_name: &str,
    channels: usize,
) {
    let ch = channels.clamp(1, MAX_LOCKED_CHANNELS);
    let ones = [1.0f32; MAX_LOCKED_CHANNELS];
    set_unity_control(stream, stream_name, pw::spa::sys::SPA_PROP_volume, &[1.0]);
    set_unity_control(stream, stream_name, pw::spa::sys::SPA_PROP_mute, &[0.0]);
    set_unity_control(
        stream,
        stream_name,
        pw::spa::sys::SPA_PROP_channelVolumes,
        &ones[..ch],
    );
    set_unity_control(stream, stream_name, pw::spa::sys::SPA_PROP_softMute, &[0.0]);
    set_unity_control(
        stream,
        stream_name,
        pw::spa::sys::SPA_PROP_softVolumes,
        &ones[..ch],
    );
}

fn restore_deviated_controls(stream: &pw::stream::Stream, stream_name: &str, plan: &RestorePlan) {
    let ones = [1.0f32; MAX_LOCKED_CHANNELS];
    if plan.volume {
        set_unity_control(stream, stream_name, pw::spa::sys::SPA_PROP_volume, &[1.0]);
    }
    if plan.mute {
        set_unity_control(stream, stream_name, pw::spa::sys::SPA_PROP_mute, &[0.0]);
    }
    if plan.soft_mute {
        set_unity_control(stream, stream_name, pw::spa::sys::SPA_PROP_softMute, &[0.0]);
    }
    if let Some(ch) = plan.channel_volumes {
        set_unity_control(
            stream,
            stream_name,
            pw::spa::sys::SPA_PROP_channelVolumes,
            &ones[..ch],
        );
    }
    if let Some(ch) = plan.soft_volumes {
        set_unity_control(
            stream,
            stream_name,
            pw::spa::sys::SPA_PROP_softVolumes,
            &ones[..ch],
        );
    }
}

/// Checks an incoming `ParamType::Props` POD and restores the deviated controls
/// if PipeWire or an external client altered volume or mute state.
///
/// Restores are gated by `guard`: once the breaker opens, no `set_control` is
/// issued and only a single `log::error!` is emitted until external state
/// stabilizes or the cooldown expires.
pub(crate) fn enforce_unity_props_if_deviated(
    stream: &pw::stream::Stream,
    stream_name: &str,
    param: &pw::spa::pod::Pod,
    guard: &mut PropsGuardState,
    negotiated_channels: usize,
) {
    let Some(deviation) = detect_props_deviation(param) else {
        guard.on_stable();
        return;
    };
    let plan = RestorePlan::for_deviation(&deviation, negotiated_channels);
    match guard.on_deviation(Instant::now()) {
        GuardDecision::Suppressed => {
            guard.record_pending_retry(plan);
        }
        GuardDecision::Tripped => {
            guard.record_pending_retry(plan);
            log::error!(
                "PropsGuard circuit breaker opened on {stream_name} stream: external Props \
                 rewrites re-attenuated the stream {MAX_BURST_RESTORES} times within \
                 {BURST_WINDOW:?} ({deviation}); restores suppressed for up to \
                 {BREAKER_COOLDOWN:?} or until external state stabilizes."
            );
        }
        GuardDecision::Restore => {
            log::warn!(
                "External PipeWire volume/mute change detected on {stream_name} stream ({deviation}); \
                 restoring unity gain (volume control is strictly internal)."
            );
            restore_deviated_controls(stream, stream_name, &plan);
        }
    }
}

/// Executes a bounded off-RT unity-control retry once the breaker cooldown expires.
///
/// Must be called outside the RT callback (under `thread_loop.lock()` while the
/// stream is alive). After [`MAX_COOLDOWN_RETRIES`] attempts without observing
/// stable `Props`, further retries stop until external state stabilizes.
pub(crate) fn retry_props_if_due(
    stream: &pw::stream::Stream,
    stream_name: &str,
    guard: &mut PropsGuardState,
    now: Instant,
) {
    match guard.take_due_retry(now) {
        RetryAction::None => {}
        RetryAction::Restore(plan) => {
            log::warn!(
                "PropsGuard cooldown elapsed on {stream_name} stream; \
                 retrying unity control restoration (attempt {}/{MAX_COOLDOWN_RETRIES}).",
                guard.retry_attempts
            );
            restore_deviated_controls(stream, stream_name, &plan);
        }
        RetryAction::Exhausted => {
            log::error!(
                "PropsGuard exhausted {MAX_COOLDOWN_RETRIES} cooldown retries on {stream_name} \
                 stream; pausing further automatic restores until external state stabilizes."
            );
        }
    }
}

#[cfg(test)]
#[path = "props_guard_test.rs"]
mod tests;
