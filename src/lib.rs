// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! `nam_audio_pipe` — Low-latency PipeWire audio host and standalone engine.
//!
//! Provides real-time PipeWire node setup, lock-free SPSC channel communication,
//! automatic resampler and CabSim management, and asynchronous WAV recording.

// The engine's legacy `GainLUT` is deprecated in favour of
// `db_to_linear_fast`; the host keeps the exact LUT path until the shared
// migration lands, so the deprecation is acknowledged crate-wide.
#![allow(deprecated)]
// Non-test production code must not rely on `unwrap`/`expect`: every fallible
// path returns a typed error, and RT-adjacent invariants are handled with
// explicit `let ... else`/`debug_assert!` instead of panics. Modules
// compiled only for the `testing` feature are test support, not production.
#![cfg_attr(
    not(any(test, feature = "testing")),
    warn(clippy::unwrap_used, clippy::expect_used)
)]

pub mod dsp;
pub mod receipt;
pub mod recording;
pub mod standalone;
#[cfg(feature = "testing")]
pub mod testing;

/// Real-time heap-allocation audit allocator (feature `heap-audit`).
///
/// Intercepts every heap request so the RT-safety heap-audit unit tests
/// (`cabsim_swap` swap transitions) can prove zero allocations on
/// the audio-thread paths via [`neural_amp_modeler_rs::common::alloc_audit`].
#[cfg(feature = "heap-audit")]
#[global_allocator]
static GLOBAL: neural_amp_modeler_rs::common::alloc_audit::CountingAllocator =
    neural_amp_modeler_rs::common::alloc_audit::CountingAllocator;
