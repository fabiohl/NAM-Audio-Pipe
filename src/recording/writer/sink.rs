// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use anyhow::Result;
use std::path::{Path, PathBuf};

use crate::recording::buffer::{AlignedBlock, AudioMetadata, MAX_BLOCK_SIZE};
use crate::recording::io::WriteAt;
use crate::recording::space::FreeSpace;

use super::wav::AsyncWavWriter;

/// Factory that creates the per-part WAV writer consumed by the drain loop.
///
/// Injectable: the production sink opens real `io_uring` files under the output
/// directory, while tests drive the full loop against a mock writer so the
/// shutdown decoupling and the integral drain are proven deterministically
/// without a real kernel.
pub(crate) trait WavSink {
    /// Concrete writer type produced by [`WavSink::create`].
    type Writer: WavWriter;

    /// Creates a new capture writer for segment `part` with `metadata`,
    /// returning the writer and the actual file path.
    async fn create(&self, part: u32, metadata: AudioMetadata) -> Result<(Self::Writer, PathBuf)>;

    /// Returns the bytes available to the capture writer for `metadata`.
    ///
    /// `None` means "unknown": either the sink has no probe (test sinks) or the
    /// probe itself failed (e.g. a transient `statvfs` error). Callers must
    /// distinguish this from a *successful* probe reporting comfortable headroom
    /// so a transient failure never clears an active low-space warning.
    ///
    /// The production [`TokioUringSink`] overrides this with `statvfs`; the
    /// default keeps non-production sinks space-agnostic.
    fn free_bytes(&self, _metadata: &AudioMetadata) -> Option<u64> {
        None
    }

    /// Cadence of the periodic free-space re-check.
    ///
    /// Production uses [`crate::recording::space::SPACE_CHECK_INTERVAL`]; tests
    /// override it with a zero interval to prove the drain loop probes space
    /// independently of ring occupancy, without waiting a real minute.
    fn space_check_interval(&self) -> std::time::Duration {
        crate::recording::space::SPACE_CHECK_INTERVAL
    }
}

/// Minimal per-file surface the drain loop needs from a live WAV writer.
pub(crate) trait WavWriter {
    /// Stream metadata of the currently open capture.
    fn metadata(&self) -> AudioMetadata;

    /// Returns `true` if writing `sample_count` samples would overflow the
    /// `u32` RIFF size field (triggers a sequential `_partN` rollover).
    fn would_overflow(&self, sample_count: usize) -> bool;

    /// Persists one audio block fully (short-write safe).
    async fn write_block(&mut self, block: &AlignedBlock<MAX_BLOCK_SIZE>) -> Result<()>;

    /// Persists `frames` stereo frames of digital silence.
    async fn write_silence(&mut self, frames: usize) -> Result<()>;

    /// Returns `true` when a periodic header checkpoint is due.
    fn checkpoint_due(&self) -> bool;

    /// Rewrites the header with the running byte count and `fsync`s it, without
    /// advancing the write offsets or the byte accounting.
    async fn checkpoint(&mut self) -> Result<()>;

    /// Rewrites the header with the final byte count and issues `fsync`.
    async fn finalize(&mut self) -> Result<()>;
}

impl<W: WriteAt> WavWriter for AsyncWavWriter<W> {
    fn metadata(&self) -> AudioMetadata {
        self.metadata
    }

    fn would_overflow(&self, sample_count: usize) -> bool {
        AsyncWavWriter::<W>::would_overflow(self, sample_count)
    }

    async fn write_block(&mut self, block: &AlignedBlock<MAX_BLOCK_SIZE>) -> Result<()> {
        AsyncWavWriter::<W>::write_block(self, block).await
    }

    async fn write_silence(&mut self, frames: usize) -> Result<()> {
        AsyncWavWriter::<W>::write_silence(self, frames).await
    }

    fn checkpoint_due(&self) -> bool {
        AsyncWavWriter::<W>::checkpoint_due(self)
    }

    async fn checkpoint(&mut self) -> Result<()> {
        AsyncWavWriter::<W>::checkpoint(self).await
    }

    async fn finalize(&mut self) -> Result<()> {
        AsyncWavWriter::<W>::finalize(self).await
    }
}

/// Production [`WavSink`]: creates real `io_uring`-backed capture files under
/// the configured output directory.
pub(crate) struct TokioUringSink<'a> {
    /// Output directory for capture files.
    pub(crate) base_dir: &'a Path,
    /// Injectable free-space probe used for the low-space pre-warning.
    pub(crate) space: &'a dyn FreeSpace,
}

impl WavSink for TokioUringSink<'_> {
    type Writer = AsyncWavWriter<tokio_uring::fs::File>;

    async fn create(&self, part: u32, metadata: AudioMetadata) -> Result<(Self::Writer, PathBuf)> {
        AsyncWavWriter::create(self.base_dir, part, metadata).await
    }

    fn free_bytes(&self, _metadata: &AudioMetadata) -> Option<u64> {
        self.space.available_bytes(self.base_dir).ok()
    }
}
