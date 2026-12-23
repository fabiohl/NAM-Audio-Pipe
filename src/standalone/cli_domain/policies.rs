// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

/// Level policy applied to a cabinet impulse response before convolution.
///
/// Re-exported from the engine so the standalone and the plugin share the
/// exact same continuous K-weighted loudness, RMS, preserved and legacy
/// policies.
pub use neural_amp_modeler_rs::dsp::cabsim::IrLevelPolicy;

/// Parses `--ir-level-policy <MODE>`.
pub fn parse_ir_level_policy(val: &str) -> Result<IrLevelPolicy, String> {
    match val.to_ascii_lowercase().as_str() {
        "loudness" | "loudness-normalized" | "lufs" | "default" => {
            Ok(IrLevelPolicy::LoudnessNormalized)
        }
        "rms" | "rms-normalized" => Ok(IrLevelPolicy::RmsNormalized),
        "peak-normalized" | "peak" => Ok(IrLevelPolicy::PeakNormalized),
        "preserved" | "raw" | "unity" => Ok(IrLevelPolicy::Preserved),
        "legacy-nam-plugin" | "legacy" => Ok(IrLevelPolicy::LegacyNamPlugin),
        _ => Err(format!(
            "Invalid --ir-level-policy: '{val}'. Use loudness-normalized, rms, peak-normalized, preserved, or legacy-nam-plugin."
        )),
    }
}

/// Hardware playback output limit policy.
///
/// Re-exported from the engine: `Off`, `Clamp`, residual-ADAA `SoftClip`
/// (default) and 4× look-ahead `TruePeak`.
pub use neural_amp_modeler_rs::dsp::limiter::OutputLimitPolicy;

/// Parses `--output-limit <MODE>`.
pub fn parse_output_limit(val: &str) -> Result<OutputLimitPolicy, String> {
    match val.to_ascii_lowercase().as_str() {
        "off" | "none" => Ok(OutputLimitPolicy::Off),
        "clamp" | "hard-clamp" => Ok(OutputLimitPolicy::Clamp),
        "soft-clip" | "softclip" | "soft" | "default" => Ok(OutputLimitPolicy::SoftClip),
        "true-peak" | "truepeak" | "tp" => Ok(OutputLimitPolicy::TruePeak),
        _ => Err(format!(
            "Invalid --output-limit: '{val}'. Use soft-clip, true-peak, clamp, or off."
        )),
    }
}
