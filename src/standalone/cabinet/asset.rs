// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Cabinet asset detection, `1 -> 1` / `1 -> 2` neural model validation, and path labeling.

use anyhow::{Context, bail};
use neural_amp_modeler_rs::dsp::pipeline::MAX_RESAMP_BUF;
use neural_amp_modeler_rs::loader::nam_json::{NamModelData, parse_nam_json};
use neural_amp_modeler_rs::loader::namb::parse_namb;
use neural_amp_modeler_rs::models::{NamModel, StaticModel};
use std::path::Path;

/// Format kind currently held by the exclusive cabinet slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CabAssetKind {
    /// Impulse response loaded from a `.wav` file (UPOLS convolution).
    WavIr,
    /// Neural cabinet model loaded from a `.nam` JSON file (`1-in/1-out` or `1-in/2-out`).
    NamModel,
    /// Neural cabinet model loaded from a `.namb` binary file (`1-in/1-out` or `1-in/2-out`).
    NambModel,
}

impl CabAssetKind {
    /// Short uppercase format badge for CLI banner and logs.
    #[must_use]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::WavIr => "WAV",
            Self::NamModel => "NAM",
            Self::NambModel => "NAMB",
        }
    }

    /// Detects whether a file belongs to `.wav`, `.nam`, or `.namb`.
    pub fn detect(path: &Path, bytes: &[u8]) -> anyhow::Result<Self> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("wav") => Ok(Self::WavIr),
            Some("namb") => Ok(Self::NambModel),
            Some("nam") => Ok(Self::NamModel),
            _ if bytes.starts_with(b"NAMB") => Ok(Self::NambModel),
            _ if bytes.starts_with(b"RIFF") => Ok(Self::WavIr),
            _ => bail!(
                "Unsupported cabinet file extension '{}'. Expected .wav, .nam, or .namb.",
                path.display()
            ),
        }
    }
}

/// Informational metadata extracted from a neural cabinet file (display only).
#[derive(Debug, Clone, Default)]
pub struct CabNamMeta {
    /// Model architecture identifier (e.g., `WaveNet`, `LSTM`, `Linear`).
    pub architecture: String,
    /// Optional gear category from model metadata (e.g., `cab`, `ir`).
    pub gear_type: Option<String>,
    /// Optional manufacturer name from model metadata.
    pub gear_make: Option<String>,
    /// Optional cabinet model name from model metadata.
    pub gear_model: Option<String>,
    /// Native model sample rate in Hz.
    pub source_rate: u32,
}

/// Initial cabinet asset loaded at startup and retained off-RT for host rate renegotiation.
#[derive(Debug, Clone)]
pub enum InitialCabSetup {
    /// Unmodified WAV IR samples + native sample rate (policy applied per rebuild).
    WavIr {
        /// Left-channel (or mono) impulse response samples before level policy scaling.
        raw_samples: Vec<f32>,
        /// Optional right-channel samples when loading a stereo WAV IR.
        raw_samples_r: Option<Vec<f32>>,
        /// Effective IR level policy gain adjustment in dB.
        policy_gain_db: f32,
        /// Native sample rate of the WAV IR in Hz.
        source_rate: u32,
        /// Human-readable label shown in startup banner and logs.
        display_name: String,
    },
    /// Unmodified raw bytes of a validated `1-in/1-out` or `1-in/2-out` neural cabinet model.
    Nam {
        /// Raw `.nam` or `.namb` file bytes retained for off-RT host-rate rebuilds.
        raw_bytes: Vec<u8>,
        /// Detected neural cabinet format kind (`NamModel` or `NambModel`).
        kind: CabAssetKind,
        /// Native model sample rate in Hz.
        source_rate: u32,
        /// Human-readable label shown in startup banner and logs.
        display_name: String,
        /// Display-only metadata extracted from the cabinet model.
        meta: CabNamMeta,
    },
}

impl InitialCabSetup {
    /// Format kind of this loaded cabinet asset.
    #[must_use]
    pub const fn kind(&self) -> CabAssetKind {
        match self {
            Self::WavIr { .. } => CabAssetKind::WavIr,
            Self::Nam { kind, .. } => *kind,
        }
    }

    /// Disambiguated `parent/file.ext` label for banner and logs.
    #[must_use]
    pub fn display_name(&self) -> &str {
        match self {
            Self::WavIr { display_name, .. } | Self::Nam { display_name, .. } => display_name,
        }
    }
}

/// Formats `path` as `parent/file.ext` to distinguish duplicate filenames across folders.
#[must_use]
pub fn disambiguate_cab_path(path: &Path) -> String {
    let file = path
        .file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_else(|| path.to_string_lossy());
    if let Some(parent) = path.parent().and_then(|p| p.file_name()) {
        format!("{}/{file}", parent.to_string_lossy())
    } else {
        file.into_owned()
    }
}

use neural_amp_modeler_rs::loader::nam_json::{
    MAX_SEQUENTIAL_DEPTH, MAX_SEQUENTIAL_TOTAL_CHILDREN,
};

const MAX_CAB_NESTING_DEPTH: usize = MAX_SEQUENTIAL_DEPTH;
// Matches the engine's SlimmableContainer submodel cap (`validation::schema::budget::MAX_SUBMODELS`).
const MAX_CAB_SUBMODELS: usize = 8;

fn bump_cab_node_budget(total_nodes: &mut usize) -> anyhow::Result<()> {
    *total_nodes = total_nodes.checked_add(1).ok_or_else(|| {
        anyhow::anyhow!("Cabinet model structural node count overflowed the safety budget.")
    })?;
    if *total_nodes > MAX_SEQUENTIAL_TOTAL_CHILDREN {
        bail!(
            "Cabinet model exceeds maximum supported structural node budget ({MAX_SEQUENTIAL_TOTAL_CHILDREN})."
        );
    }
    Ok(())
}

fn value_channel_count(
    config: Option<&serde_json::Value>,
    key: &str,
) -> anyhow::Result<Option<usize>> {
    let Some(val) = config.and_then(|c| c.get(key)) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let ch = val
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .with_context(|| {
            format!("Cabinet model field 'config.{key}' must be a non-negative integer")
        })?;
    Ok(Some(ch))
}

fn resolve_cab_value_geometry(
    val: &serde_json::Value,
    depth: usize,
    total_nodes: &mut usize,
) -> anyhow::Result<(usize, usize)> {
    if depth > MAX_CAB_NESTING_DEPTH {
        bail!(
            "Cabinet model nesting depth exceeds maximum supported limit ({MAX_CAB_NESTING_DEPTH})."
        );
    }
    let arch = val
        .get("architecture")
        .and_then(|v| v.as_str())
        .context("Cabinet nested model is missing string 'architecture'")?;
    let config = val.get("config");
    match arch {
        "Sequential" => {
            let models = config
                .and_then(|c| c.get("models"))
                .and_then(|v| v.as_array())
                .context("Cabinet Sequential model is missing 'config.models'.")?;
            resolve_sequential_geometry(models, depth, total_nodes)
        }
        "SlimmableContainer" => {
            let submodels = config
                .and_then(|c| c.get("submodels"))
                .and_then(|v| v.as_array())
                .context("Cabinet SlimmableContainer model is missing 'config.submodels'.")?;
            let root_in = value_channel_count(config, "in_channels")?;
            let root_out = value_channel_count(config, "out_channels")?;
            resolve_container_geometry(submodels, root_in, root_out, depth, total_nodes)
        }
        _ => Ok((
            value_channel_count(config, "in_channels")?.unwrap_or(1),
            value_channel_count(config, "out_channels")?.unwrap_or(1),
        )),
    }
}

fn resolve_sequential_geometry(
    models: &[serde_json::Value],
    depth: usize,
    total_nodes: &mut usize,
) -> anyhow::Result<(usize, usize)> {
    if models.is_empty() {
        bail!("Cabinet Sequential model must declare at least one stage.");
    }
    if models.len() > MAX_SEQUENTIAL_TOTAL_CHILDREN {
        bail!(
            "Cabinet Sequential model declares {} stages, exceeding maximum budget ({MAX_SEQUENTIAL_TOTAL_CHILDREN}).",
            models.len()
        );
    }
    let mut first_in: Option<usize> = None;
    let mut prev_out: Option<usize> = None;
    for (idx, child) in models.iter().enumerate() {
        bump_cab_node_budget(total_nodes)?;
        let (child_in, child_out) = resolve_cab_value_geometry(child, depth + 1, total_nodes)
            .with_context(|| format!("Cabinet Sequential stage[{idx}] is not a valid NAM model"))?;
        if let Some(expected_in) = prev_out
            && expected_in != child_in
        {
            bail!(
                "Cabinet Sequential stage[{idx}] channel mismatch: expected {expected_in} in_channels, found {child_in}."
            );
        }
        first_in.get_or_insert(child_in);
        prev_out = Some(child_out);
    }
    Ok((first_in.unwrap_or(1), prev_out.unwrap_or(1)))
}

fn resolve_container_geometry(
    submodels: &[serde_json::Value],
    root_in: Option<usize>,
    root_out: Option<usize>,
    depth: usize,
    total_nodes: &mut usize,
) -> anyhow::Result<(usize, usize)> {
    if submodels.is_empty() {
        bail!("Cabinet SlimmableContainer model must declare at least one submodel.");
    }
    if submodels.len() > MAX_CAB_SUBMODELS {
        bail!(
            "Cabinet SlimmableContainer declares {} submodels, exceeding maximum supported limit ({MAX_CAB_SUBMODELS}).",
            submodels.len()
        );
    }
    let mut expected: Option<(usize, usize)> = match (root_in, root_out) {
        (Some(ri), Some(ro)) => Some((ri, ro)),
        _ => None,
    };
    for (idx, entry) in submodels.iter().enumerate() {
        bump_cab_node_budget(total_nodes)?;
        let model_val = entry.get("model").with_context(|| {
            format!("Cabinet SlimmableContainer submodel[{idx}] is missing 'model'")
        })?;
        let (sub_in, sub_out) = resolve_cab_value_geometry(model_val, depth + 1, total_nodes)
            .with_context(|| {
                format!("Cabinet SlimmableContainer submodel[{idx}] is not a valid NAM model")
            })?;
        if let Some((exp_in, exp_out)) = expected {
            if sub_in != exp_in || sub_out != exp_out {
                bail!(
                    "Cabinet neural container submodel[{idx}] geometry mismatch: expected {exp_in}x{exp_out}, found {sub_in}x{sub_out}."
                );
            }
        } else {
            expected = Some((sub_in, sub_out));
        }
    }
    let (in_ch, out_ch) = expected.unwrap_or((1, 1));
    if !matches!((in_ch, out_ch), (1, 1) | (1, 2)) {
        bail!("Cabinet neural models must be 1-in/1-out or 1-in/2-out (found {in_ch}x{out_ch}).");
    }
    Ok((in_ch, out_ch))
}

fn resolve_cab_channel_geometry(
    data: &NamModelData,
    depth: usize,
    total_nodes: &mut usize,
) -> anyhow::Result<(usize, usize)> {
    if depth > MAX_CAB_NESTING_DEPTH {
        bail!(
            "Cabinet model nesting depth exceeds maximum supported limit ({MAX_CAB_NESTING_DEPTH})."
        );
    }

    match data.architecture.as_str() {
        "Sequential" => {
            let Some(models) = data.config.models.as_deref() else {
                bail!("Cabinet Sequential model is missing 'config.models'.");
            };
            resolve_sequential_geometry(models, depth, total_nodes)
        }
        "SlimmableContainer" => {
            let Some(submodels) = data.config.submodels.as_deref() else {
                bail!("Cabinet SlimmableContainer model is missing 'config.submodels'.");
            };
            resolve_container_geometry(
                submodels,
                data.config.in_channels,
                data.config.out_channels,
                depth,
                total_nodes,
            )
        }
        _ => Ok((
            data.config.in_channels.unwrap_or(1),
            data.config.out_channels.unwrap_or(1),
        )),
    }
}

/// Validates that a parsed neural model is an externally `1 -> 1` or `1 -> 2` cabinet candidate.
///
/// Composite `Sequential` chains may traverse multi-channel interior stages
/// (for example `1->2->1`) as long as every stage parses cleanly, adjacent
/// channel counts match, and the outer input/output counts are `1x1` or `1x2`.
/// `SlimmableContainer` candidates must additionally keep every submodel uniform.
///
/// Post-stack WaveNet `config.head` (including the canonical multi-stage and
/// legacy forms) is accepted here: the engine loader builds and validates
/// the `PostStackHead` fail-closed, so the cabinet slot only enforces the
/// channel contract.
pub fn validate_cab_nam_data(data: &NamModelData) -> anyhow::Result<()> {
    let mut total_nodes = 0usize;
    let (in_ch, out_ch) = resolve_cab_channel_geometry(data, 0, &mut total_nodes)?;
    if !matches!((in_ch, out_ch), (1, 1) | (1, 2)) {
        bail!("Cabinet neural models must be 1-in/1-out or 1-in/2-out (found {in_ch}x{out_ch}).");
    }
    Ok(())
}

/// Parses `.nam` or `.namb` cabinet bytes, enforcing the 1x1 or 1x2 channel contract while
/// ignoring amp `gear_*` metadata restrictions and calibration fields.
pub fn parse_and_validate_cab_nam(
    bytes: &[u8],
    kind: CabAssetKind,
) -> anyhow::Result<(NamModelData, CabNamMeta)> {
    let data = match kind {
        CabAssetKind::NamModel => {
            let text =
                std::str::from_utf8(bytes).context("Cabinet .nam file is not valid UTF-8")?;
            parse_nam_json(text).context("Failed to parse cabinet .nam JSON")?
        }
        CabAssetKind::NambModel => {
            parse_namb(bytes).context("Failed to parse cabinet .namb binary")?
        }
        CabAssetKind::WavIr => bail!("Expected neural cabinet bytes, got WAV IR kind"),
    };
    validate_cab_nam_data(&data)?;
    let source_rate = data
        .sample_rate
        .unwrap_or(48_000.0)
        .round()
        .clamp(1.0, 768_000.0) as u32;
    let meta = CabNamMeta {
        architecture: data.architecture.clone(),
        gear_type: data.metadata.as_ref().and_then(|m| m.gear_type.clone()),
        gear_make: data.metadata.as_ref().and_then(|m| m.gear_make.clone()),
        gear_model: data.metadata.as_ref().and_then(|m| m.gear_model.clone()),
        source_rate,
    };
    Ok((data, meta))
}

pub(super) fn prewarm_cab_model(model: &mut StaticModel) {
    model.prewarm_reset();
    for _ in 0..64 {
        let rem = model.prewarm_step(MAX_RESAMP_BUF);
        if rem == 0 || model.prewarm_complete() {
            break;
        }
    }
}
