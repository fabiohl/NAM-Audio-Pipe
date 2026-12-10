// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Minimal stereo IEEE-float WAV writer for cabinet-IR integration tests.
//!
//! `neural_amp_modeler_rs::testing::wav` only ships a mono writer, so the
//! stereo-IR fixture needed by the cabinet tests is written here via the
//! same `hound` crate the pipeline already depends on.

use std::path::Path;

/// Writes a stereo interleaved IEEE-float32 WAV with `left`/`right` as the
/// channel data. Both slices must have equal length.
///
/// # Panics
/// Panics if the channel slices differ in length or if the write fails.
pub fn write_stereo_wav_f32(
    path: &Path,
    left: &[f32],
    right: &[f32],
    sample_rate: u32,
) -> std::io::Result<()> {
    assert_eq!(
        left.len(),
        right.len(),
        "stereo WAV channels must have equal length"
    );
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).map_err(std::io::Error::other)?;
    for (&l, &r) in left.iter().zip(right.iter()) {
        writer.write_sample(l).map_err(to_io)?;
        writer.write_sample(r).map_err(to_io)?;
    }
    writer.finalize().map_err(std::io::Error::other)
}

fn to_io(e: hound::Error) -> std::io::Error {
    std::io::Error::other(e)
}
