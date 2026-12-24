// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Post-instance teardown observations and reconnect decisions.

use super::super::SharedBackendStatus;
use super::super::reconnect::ReconnectCycle;
use super::super::run_lifecycle::{
    chain_failure_cause, interrupted_backoff_failure, sleep_interruptible,
};
use crate::standalone::colors::Colorize;
use neural_amp_modeler_rs::common::spsc::RtStatusFlags;
use std::time::Duration;

pub(super) enum AfterTeardown {
    Exit,
    Reconnect,
}

pub(super) use crate::standalone::rt_setup::rt_log_mark::PlaybackClaimGuard;

/// Reason attached to the RT panic failure. When another failure already
/// describes the instance, this text is appended so both causes survive.
const RT_PANIC_REASON: &str =
    "panic captured in an RT callback closure (observed at shutdown — never a clean exit)";

/// Observes the fatal RT panic latch and returns whether the instance must end
/// terminally.
///
/// Terminality depends only on the latch: a backend failure recorded earlier
/// does not hide a contained panic, which must never be followed by a
/// reconnect (the latch persists and keeps the RT callback muted). The
/// deferred payload is flushed off-RT, and the panic is attached to the
/// instance failure as secondary context when one already exists.
pub(super) fn observe_late_panic(
    rt_status: &RtStatusFlags,
    instance_failure: &mut Option<(&'static str, String)>,
) -> bool {
    if !rt_status.check_flag(super::super::rt_callback::RT_STATUS_PANIC_CAPTURED) {
        return false;
    }
    // A panic may have been deferred on the RT thread and only observed here
    // (for example when SHUTDOWN latched during the control-loop wait, or an
    // earlier backend failure broke the loop). Flush it so the payload and
    // crash report are never lost.
    super::super::rt_panic::flush_deferred_panic();

    match instance_failure {
        None => {
            *instance_failure = Some(("rt_callback", RT_PANIC_REASON.to_owned()));
        }
        Some((stream, reason)) if *stream != "rt_callback" => {
            reason.push_str("; also: ");
            reason.push_str(RT_PANIC_REASON);
        }
        Some(_) => {}
    }
    true
}

/// Folds a failure retained across a reconnect episode into the current
/// instance failure. The current instance cause stays primary; the pending
/// cause is appended as secondary context, or becomes primary when the
/// instance ended without a newer failure (for example SIGTERM before the
/// reconnected streams were confirmed healthy).
pub(super) fn merge_pending_failure(
    instance_failure: Option<(&'static str, String)>,
    pending_failure: Option<(&'static str, String)>,
) -> Option<(&'static str, String)> {
    match (instance_failure, pending_failure) {
        (Some((stream, reason)), Some((prev_stream, prev_reason))) => {
            if stream == prev_stream && reason == prev_reason {
                Some((stream, reason))
            } else {
                Some(chain_failure_cause(
                    stream,
                    reason,
                    Some(&(prev_stream, prev_reason)),
                ))
            }
        }
        (Some(current), None) => Some(current),
        (None, Some(pending)) => Some(pending),
        (None, None) => None,
    }
}

/// Reads a backend failure published during stream teardown and attaches it to
/// the instance diagnosis. Expected teardown events (`Unconnected` while the
/// teardown latch or shutdown is active) are filtered by
/// [`observe_stream_state`](super::super::status::observe_stream_state); a
/// genuine `StreamState::Error` is preserved even when a panic or an earlier
/// backend cause is already primary.
pub(super) fn observe_late_backend_failure(
    backend_status: &SharedBackendStatus,
    instance_failure: &mut Option<(&'static str, String)>,
) {
    let Some((stream, reason)) = backend_status.failure() else {
        return;
    };
    match instance_failure {
        None => {
            *instance_failure = Some((stream, reason));
        }
        Some((current_stream, current_reason)) => {
            let already_recorded = *current_stream == stream
                && (current_reason == &reason
                    || current_reason
                        .strip_prefix(&reason)
                        .is_some_and(|rest| rest.starts_with("; ")));
            if already_recorded {
                return;
            }
            current_reason.push_str("; also: backend failure during teardown (");
            current_reason.push_str(stream);
            current_reason.push_str("): ");
            current_reason.push_str(&reason);
        }
    }
}

pub(super) fn decide_after_teardown(
    instance_failure: Option<(&'static str, String)>,
    panic_is_terminal: bool,
    reconnect: &mut ReconnectCycle,
    backend_status: &SharedBackendStatus,
) -> (AfterTeardown, Option<(&'static str, String)>) {
    decide_after_teardown_with(
        instance_failure,
        panic_is_terminal,
        reconnect,
        backend_status,
        sleep_interruptible,
    )
}

/// Same as [`decide_after_teardown`] with the backoff sleeper injected; the
/// sleeper returns `true` when shutdown interrupted the wait.
///
/// While a reconnect is approved the failure is returned as pending context
/// (`AfterTeardown::Reconnect` + `Some`), so the caller keeps it until the new
/// instance confirms healthy streaming and can still report it if shutdown or
/// a later setup failure ends the process first.
pub(super) fn decide_after_teardown_with(
    instance_failure: Option<(&'static str, String)>,
    panic_is_terminal: bool,
    reconnect: &mut ReconnectCycle,
    backend_status: &SharedBackendStatus,
    sleep: impl FnOnce(Duration) -> bool,
) -> (AfterTeardown, Option<(&'static str, String)>) {
    match instance_failure {
        None => (AfterTeardown::Exit, None),
        Some((stream, reason)) => {
            if panic_is_terminal {
                return (AfterTeardown::Exit, Some((stream, reason)));
            }
            if let Some(backoff) = reconnect.begin_attempt() {
                log::warn!(
                    "{} PipeWire backend lost the '{stream}' stream ({reason}). \
                     Reconnect attempt {}/{} in {:?} (total backoff budget {:?}) — \
                     DSP state (models/IRs/recording) is preserved.",
                    "🔁".yellow(),
                    reconnect.attempts_made(),
                    reconnect.policy().max_attempts,
                    backoff,
                    reconnect.policy().total_backoff_budget(),
                );
                backend_status.begin_reconnect(
                    reconnect.attempts_made(),
                    reconnect.policy().max_attempts,
                    backoff,
                );
                if sleep(backoff) {
                    // SHUTDOWN interrupted the retry: the backend already
                    // failed, so the exit code must preserve that failure.
                    return (
                        AfterTeardown::Exit,
                        Some(interrupted_backoff_failure(stream, reason)),
                    );
                }
                (AfterTeardown::Reconnect, Some((stream, reason)))
            } else {
                (AfterTeardown::Exit, Some((stream, reason)))
            }
        }
    }
}

#[cfg(test)]
#[path = "teardown_test.rs"]
mod tests;
