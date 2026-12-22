// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Helper functions executed inside the capture stream's `process()` RT callback.
//!
//! All functions in this module follow the absolute callback rules:
//! - Zero heap allocation
//! - Zero I/O
//! - Zero mutexes

use neural_amp_modeler_rs::common::spsc::RtStatusFlags;

mod cabsim_swap;
mod commands;
mod epilogue;
mod os_swap;
mod pipeline;
mod process;
mod prologue;
mod rate_sync;
mod recording_tx;
mod resampler_swap;
mod slimmable_swap;
mod spa_contract;

/// Offline RT swap-stress harness, available only under the `testing` feature.
/// Reproduces the full capture-callback drain sequence with no PipeWire daemon
/// so integration tests can soak concurrent swaps and run the zero-allocation
/// heap audit.
#[cfg(feature = "testing")]
pub mod harness;

#[cfg(test)]
pub use cabsim_swap::drain_cabsims;
pub use cabsim_swap::{CabSimSwapDrain, cabsim_swap_drain, drain_cabsims_with_slot_status};
#[cfg(feature = "testing")]
pub use commands::MAX_PARAM_BUDGET;
pub use commands::{
    OsSwapDrain, STRUCTURAL_POPS_PER_CALLBACK, STRUCTURAL_SWAPS_PER_CALLBACK, SlimmableSwapDrain,
    drain_os_engines_with_status, drain_slimmable_models, os_swap_drain, receive_commands,
    slimmable_swap_drain, try_slimmable_rebuild,
};
pub(crate) use epilogue::capture_epilogue;
#[cfg(test)]
pub(crate) use epilogue::{
    adaptive_update_due, cabsim_partition_to_request, cabsim_rebuild_needed, nam_cab_rebuild_needed,
};
#[cfg(test)]
pub(crate) use pipeline::run_capture_dsp_pipeline;
#[cfg(test)]
pub(crate) use process::PipeCabRuntime;
#[cfg(feature = "testing")]
pub(crate) use process::RtDspParts;
pub(crate) use process::assemble_rt_dsp;
pub use process::process_dsp_buffer;
pub use prologue::{PrologueOutcome, rt_quantum_prologue};
pub use rate_sync::{RateSyncState, sync_rate};
#[cfg(feature = "testing")]
pub use recording_tx::{send_recording_audio, send_recording_silence};
#[cfg(test)]
pub use resampler_swap::drain_resamplers;
pub use resampler_swap::{ResamplerSwapDrain, drain_resamplers_with_status, resampler_swap_drain};
#[cfg(not(feature = "testing"))]
pub(crate) use spa_contract::handle_spa_pair_fail_closed;
#[cfg(feature = "testing")]
pub use spa_contract::{handle_spa_pair_fail_closed, resolve_capture_chunk_window};
pub(crate) use spa_contract::{silence_available_datas, stamp_chunk};

/// RT fatal flag raised when a panic is captured inside an RT callback closure.
///
/// Defined by `NeuralAmpModeler-rs`'s `common::spsc` as a public alias for
/// `RT_STATUS_PROCESSOR_POISONED` (bit 31) in the shared `status_bits` `AtomicU64`,
/// keeping the RT→Main silent signaling on the same latch as every other RT status flag.
/// The main control loop observes it (`status::observe_rt_panic`) and drives the
/// ordered teardown — never an `abort` with a corrupted capture.
pub use neural_amp_modeler_rs::common::spsc::RT_STATUS_PANIC_CAPTURED;

/// Executes the body of an RT callback closure under `catch_unwind`, containing
/// any panic before it reaches the `pipewire` crate's `extern "C"` trampoline.
///
/// On a captured panic the fatal [`RT_STATUS_PANIC_CAPTURED`] flag is raised
/// and `false` is returned — the closure returns without processed audio and
/// the control loop observes the flag (< 100 ms), transitions the backend to
/// `Failed` and runs the ordered shutdown (thread-loop stop, GC drain,
/// `RecordingWorkerGuard::shutdown` finalizing the WAV). The unwind never
/// crosses the FFI boundary, so the process never aborts with a corrupt
/// capture.
///
/// If [`RT_STATUS_PANIC_CAPTURED`] was already raised during this audio session,
/// subsequent invocations immediately return `false` without executing `body`.
/// This prevents repeated panic hook executions (fsync, diagnostic bundle dumps)
/// within the SCHED_FIFO thread while the PipeWire data loop continues to invoke
/// `process()` during the control loop observation window (≤100 ms).
///
/// `catch_unwind` itself performs **zero heap allocations on the success path**
/// (verified by the heap-audit gate); the closure body must uphold the RT
/// zero-alloc/zero-IO/zero-lock contract.
#[inline]
pub(crate) fn run_rt_callback_body<F>(rt_status: &RtStatusFlags, body: F) -> bool
where
    F: FnOnce() + std::panic::UnwindSafe,
{
    if rt_status.check_flag(RT_STATUS_PANIC_CAPTURED) {
        return false;
    }

    match std::panic::catch_unwind(body) {
        Ok(()) => true,
        Err(payload) => {
            // Terminal panic: the payload is deliberately leaked instead of
            // dropped. Dropping a `Box<dyn Any + Send>` calls `free()` from
            // inside the SCHED_FIFO callback; one leaked payload per fatal
            // panic (the latch checked on entry guarantees at most one) is the RT-safe
            // trade-off and keeps `free@GLIBC`/`free@plt` out of the hot path.
            core::mem::forget(payload);
            rt_status.set_flag(RT_STATUS_PANIC_CAPTURED);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neural_amp_modeler_rs::common::spsc::RtStatusFlags;

    #[test]
    #[cfg(feature = "testing")]
    fn rt_panic_captured_sets_fatal_flag_no_abort() {
        // A panic inside an RT callback body is contained by `catch_unwind` — it
        // never propagates to the `pipewire` C trampoline (no `abort`) and
        // raises the fatal `RT_STATUS_PANIC_CAPTURED` latch for the control
        // loop to run the ordered teardown.
        let rt = RtStatusFlags::default();
        let ok = run_rt_callback_body(
            &rt,
            std::panic::AssertUnwindSafe(|| {
                panic!("injected RT callback panic");
            }),
        );
        assert!(!ok, "panicking body must report failure");
        assert!(
            rt.check_flag(RT_STATUS_PANIC_CAPTURED),
            "panic must raise the fatal RT flag"
        );
    }

    #[test]
    fn rt_panic_captured_latch_prevents_body_reexecution() {
        let rt = RtStatusFlags::default();
        rt.set_flag(RT_STATUS_PANIC_CAPTURED);

        let mut body_ran = false;
        let ok = run_rt_callback_body(
            &rt,
            std::panic::AssertUnwindSafe(|| {
                body_ran = true;
            }),
        );
        assert!(!ok, "must return false when panic was already captured");
        assert!(
            !body_ran,
            "body must not execute when panic was already captured"
        );
    }

    #[test]
    #[cfg(feature = "testing")]
    fn rt_subsequent_callbacks_suppressed_after_first_panic() {
        let rt = RtStatusFlags::default();
        let mut executions = 0;

        // First invocation panics and sets the latch.
        let ok1 = run_rt_callback_body(
            &rt,
            std::panic::AssertUnwindSafe(|| {
                executions += 1;
                panic!("first panic");
            }),
        );
        assert!(!ok1);
        assert_eq!(executions, 1);
        assert!(rt.check_flag(RT_STATUS_PANIC_CAPTURED));

        // Subsequent invocations must be suppressed without running the body again.
        for _ in 0..5 {
            let ok_subsequent = run_rt_callback_body(
                &rt,
                std::panic::AssertUnwindSafe(|| {
                    executions += 1;
                    panic!("subsequent panic should never happen");
                }),
            );
            assert!(!ok_subsequent);
        }
        assert_eq!(
            executions, 1,
            "body must not be re-executed after initial panic"
        );
    }

    #[test]
    fn rt_callback_body_completes_without_flag() {
        let rt = RtStatusFlags::default();
        let mut executed = false;
        let ok = run_rt_callback_body(
            &rt,
            std::panic::AssertUnwindSafe(|| {
                executed = true;
            }),
        );
        assert!(ok, "non-panicking body must report success");
        assert!(executed, "body must run exactly once");
        assert!(
            !rt.check_flag(RT_STATUS_PANIC_CAPTURED),
            "no panic must not raise the fatal flag"
        );
    }

    #[test]
    #[cfg(all(feature = "testing", feature = "heap-audit"))]
    fn rt_callback_catch_unwind_wrapper_zero_alloc() {
        use neural_amp_modeler_rs::common::alloc_audit::{
            TrackingGuard, get_alloc_count, get_dealloc_count, get_realloc_count,
        };
        let rt = RtStatusFlags::default();
        let (allocs, deallocs, reallocs) = {
            let _guard = TrackingGuard::new();
            for _ in 0..1000 {
                let ok = run_rt_callback_body(&rt, std::panic::AssertUnwindSafe(|| {}));
                assert!(ok);
            }
            (get_alloc_count(), get_dealloc_count(), get_realloc_count())
        };
        // Measured: alloc=0, dealloc=0, realloc=0 (1000 catch_unwind cycles).
        assert_eq!(allocs, 0, "catch_unwind wrapper allocated on RT: {allocs}");
        assert_eq!(
            deallocs, 0,
            "catch_unwind wrapper deallocated on RT: {deallocs}"
        );
        assert_eq!(
            reallocs, 0,
            "catch_unwind wrapper reallocated on RT: {reallocs}"
        );
    }
}
