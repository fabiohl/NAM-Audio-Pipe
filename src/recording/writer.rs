// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Asynchronous WAV writer abstraction and `io_uring`-backed sink.
//!
//! Extracted from [`crate::recording::disk`] so file-level header management,
//! RIFF 4 GiB overflow bounds, and periodic durability checkpoints stay
//! cleanly separated from ring/pool orchestration.

mod sink;
mod wav;

pub(crate) use sink::{TokioUringSink, WavSink, WavWriter};
pub use wav::CHECKPOINT_INTERVAL_SECS;
#[cfg(test)]
pub(crate) use wav::{AsyncWavWriter, create_new_capture};
