// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! DSP audio processing core using `pipewire-rs`.
//!
//! This is the "heart" of NAM-Audio-Pipe: the module that processes audio in
//! real time. It receives raw audio samples from PipeWire (the Linux sound
//! server), passes them through the "neural engine", and delivers the processed
//! final result to the hardware via a dual-stream architecture.
//!
//! ## Dual-Stream Architecture with DspBridge
//!
//! PipeWire copies buffers to the monitor port **before** calling `process()`.
//! Therefore, in-place modifications on a single `Audio/Sink` stream would be invisible
//! to the hardware. The solution uses two streams:
//!
//! 1. **Capture stream** (`Audio/Sink`, `Direction::Input`) — acts as a Virtual Sink
//!    that receives audio from apps, applies the DSP chain (gain + neural inference)
//!    and writes the result to `DspBridge`.
//! 2. **Playback stream** (`Stream/Output/Audio`, `Direction::Output`) — acts as a
//!    playback client that reads from `DspBridge` and delivers to hardware.
//!
//! The `DspBridge` is a `#[repr(align(128))]` buffer shared between the two
//! closures via raw pointer, with lock-free synchronization via `Ordering::Release/Acquire`
//! and an atomic generation counter.
//!
//! ## Intra-cycle ordering guarantee (0 quantum extra latency)
//!
//! Both streams share `node.group = "nam-audio-pipe-dsp"` and
//! `node.link-group = "nam-audio-pipe-link-group"`, co-scheduling them on the
//! same PipeWire driver/data-loop, while explicit causal ordering within each
//! quantum is enforced via `StreamFlags::TRIGGER` (`PW_STREAM_FLAG_TRIGGER`):
//!
//! 1. The playback stream is connected with `StreamFlags::TRIGGER`, so PipeWire
//!    does not schedule playback until explicitly triggered.
//! 2. Capture `process()` runs → DSP pipeline → writes `DspBridge` with `Release`.
//! 3. Capture `process()` invokes `pw_stream_trigger_process()` through
//!    `PlaybackTriggerSlot` (and also triggers on prologue skip so playback
//!    delivers deterministic silence and recycles its SPA buffer).
//! 4. Playback `process()` runs → reads `DspBridge` with `Acquire` → delivers
//!    to hardware within the same quantum (0 extra quantum latency, even when
//!    upstream follower nodes feed `NAM-Audio-Pipe-input`).
//!
//! `SilenceReason::Early` and `StreamStatusFlags::playback_early_callbacks`
//! remain as a regression sentinel (`0` expected in steady state), and
//! `StreamStatusFlags::playback_trigger_errors` tracks any active-stream trigger
//! failures off-RT. The PipeWire library version (`>= 0.3.41` required) is
//! reported at startup via `pw_get_library_version()` in `SystemSnapshot`.
//!
//! ## Dual-stream validation via `pw_stream::time()`
//!
//! The intra-cycle ordering guarantee was empirically validated using
//! `pw_stream::time()` — the PipeWire API that retrieves the stream clock
//! time in nanoseconds. By logging `pw_stream::time()` at both the capture
//! and playback `process()` entry points across multiple test sessions,
//! we confirmed that the capture stream consistently executes before the
//! playback stream within the same quantum, with no extra cycle of latency.
//! This confirms the 0-quantum-extra-latency property of the dual-stream
//! topology with `node.group` scheduling.
//!
//! Ref: [PipeWire Graph Scheduling](https://docs.pipewire.org/page_scheduling.html)
//!
//! ## Absolute rules of this module (why are they so strict?)
//!
//! In the `process()` callback (the function called hundreds of times per second by PipeWire):
//! - **Zero heap allocation** — we never request new memory from the system during processing.
//! - **Zero I/O** — we never write to the terminal or files; status is reported via atomic flags.
//! - **Zero mutexes** — we never lock/wait for other threads.
//!
//! These rules exist because any pause, no matter how small, would cause clicks and glitches in
//! the audio — unacceptable for a musician playing live.
//!
//! ## Processing flow (Capture callback)
//!
//! The `process()` callback follows this sequence for each audio block:
//! 1. **Noise Gate and Input Gain** — Evaluates signal energy and applies the initial gain (pre-DSP).
//! 2. `NamResampler::process_input()` — Converts sample rate to the compatible rate (usually 48 kHz).
//! 3. **WaveNet/LSTM neural inference** — The neural engine that processes the audio signal.
//! 4. `NamResampler::process_output()` — Converts back to the original host sample rate.
//! 5. **Output Gain and Clipping** — Applies the final volume and detects digital saturation.
//! 6. **Write to `DspBridge`** — Publishes the result with `Ordering::Release` to the playback callback.
//!
//! When no model is loaded, the engine operates in **True-Bypass** (the input signal passes clean).
//! When the PipeWire sample rate is the same as the nam model, the resampler operates in bypass without overhead.

mod bridge;
mod capture;
mod handlers;
pub mod identity;
pub mod latency;
pub mod log_redirect;
pub mod output_pw;
pub(crate) mod overload;
mod playback;
mod props_guard;
mod reconnect;
mod rt_callback;
pub mod rt_log_ring;
pub(crate) mod rt_panic;
mod run;
mod run_lifecycle;
pub mod spa_format;
pub mod status;
pub mod stream_status;
pub(crate) mod trigger;
mod wakeup;

pub use log_redirect::{
    init_pipewire_logging, is_pipewire_logging_installed, restore_pipewire_logging,
};
pub use output_pw::PipewireHostConfig;
pub use rt_callback::STRUCTURAL_POPS_PER_CALLBACK;
pub use rt_panic::install_deferred_rt_hook;
pub use run::{HostCabinetOptions, run_pipewire_host, run_pipewire_host_with_cabinet};
pub use status::{
    BackendState, BackendStatusSnapshot, SharedBackendStatus, TeardownGuard, observe_rt_panic,
    observe_stream_state,
};
pub use stream_status::StreamStatusFlags;
pub use wakeup::ControlPlaneWakeup;

/// Number of playback quanta after the playback stream enters `Streaming`
/// during which bridge clock-drift drops are treated as the expected startup
/// ramp (the off-RT pre-rolled silence block plus the capture producer's first
/// blocks) rather than real drift. Within this window the telemetry loop
/// suppresses the `Drifting detected` warning and does not account the drops.
pub const PLAYBACK_BRINGUP_QUANTUMS: u32 = 4;

/// Hard cap on consecutive telemetry polls that may suppress bridge drift
/// drops while inside the bring-up window. If playback stalls before reaching
/// [`PLAYBACK_BRINGUP_QUANTUMS`], the budget is exhausted and drift drops are
/// accounted/warned normally, so suppression can never be indefinite
/// Re-armed whenever `playback_quantums` advances.
pub const MAX_BRINGUP_SUPPRESSED_POLLS: u32 = 32;

/// Offline RT swap-stress harness — full capture-callback drain
/// sequence + DSP with no PipeWire daemon. Compiled only under `testing`.
#[cfg(feature = "testing")]
pub use rt_callback::harness::RtSwapHarness;
#[cfg(feature = "testing")]
pub use rt_callback::{
    MAX_PARAM_BUDGET, PrologueOutcome, RateSyncState, handle_spa_pair_fail_closed,
    resolve_capture_chunk_window, send_recording_audio, send_recording_silence,
    try_slimmable_rebuild,
};
#[cfg(feature = "testing")]
pub use rt_log_ring::TestingLogRingProbe;

// Re-exports for test module compatibility (pw_host_test.rs).
#[cfg(test)]
pub(crate) use neural_amp_modeler_rs::dsp::pipeline::{
    BridgeRef, DspBridge, DspBridgeReader, DspBridgeWriter,
};

#[cfg(test)]
#[path = "pw_host_test.rs"]
mod pw_host_test;
