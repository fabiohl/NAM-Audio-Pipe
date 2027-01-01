// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! Typed build-provenance receipt schema for the canonical Pipe artifact
//! (`target/dist/build-receipt.json`).
//!
//! `utils/build-release.sh` owns the build; the receipt is emitted by
//! `src/bin/pipe_long_receipt.rs build-receipt` so the shell never fabricates
//! JSON and the engine provenance is always read from `Cargo.lock` (never from
//! a sibling checkout).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::Path;

/// Machine-readable build receipt capturing git provenance, engine pin, optimizations, and artifacts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BuildReceipt {
    /// Receipt schema version identifier.
    pub schema_version: String,
    /// UTC ISO-8601 timestamp when the receipt was emitted.
    pub timestamp_utc: String,
    /// Overall build discipline outcome (`PASS`, `PASS_WITH_GAPS`, or `FAIL`).
    pub status: String,
    /// Whether the build ran under `--strict` fail-closed mode.
    pub strict_mode: bool,
    /// Typed gap identifiers recorded during the build.
    #[serde(default)]
    pub gaps: Vec<String>,
    /// Package name and version from `Cargo.toml`.
    pub package: PackageInfo,
    /// Repository, lockfile, toolchain, and run provenance.
    pub provenance: BuildProvenance,
    /// Resolved `neural-amp-modeler-rs` engine dependency provenance.
    pub engine_provenance: EngineProvenance,
    /// PGO, BOLT, and hot-path codegen verification summary.
    pub optimizations: BuildOptimizations,
    /// Optional PGO workload coverage summary when PGO ran.
    #[serde(default)]
    pub pgo_workload: Option<PgoWorkloadInfo>,
    /// Built binary and optional package artifact paths with SHA-256 digests.
    pub artifacts: BuildArtifacts,
}

/// Package name and semantic version recorded in [`BuildReceipt`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PackageInfo {
    /// Crate/package name.
    pub name: String,
    /// Semantic version string.
    pub version: String,
}

/// Repository, lockfile, toolchain, and run identifier provenance for a release build.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BuildProvenance {
    /// Git commit SHA built.
    pub git_commit: String,
    /// Git branch name active at build time.
    pub git_branch: String,
    /// Whether the repository had uncommitted modifications.
    pub git_dirty: bool,
    /// SHA-256 digest of `Cargo.lock`.
    pub cargo_lock_sha256: String,
    /// `rustc --version` output string.
    pub rustc_version: String,
    /// Effective compiler flags used for the build.
    pub rustflags: String,
    /// Run identifier linking build, long-audit, and certification steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// Resolved dependency provenance for `neural-amp-modeler-rs`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EngineProvenance {
    /// Dependency source kind (e.g. `crates.io`, `git`, `path`, or `missing_lockfile`).
    pub dependency_type: String,
    /// Resolved crate version string.
    pub version: String,
    /// Registry checksum from `Cargo.lock`, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
    /// Resolved commit SHA of a local or git engine checkout, when inspected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_commit: Option<String>,
    /// Whether the resolved engine checkout had uncommitted changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_dirty: Option<bool>,
    /// Expected `ENGINE_COMMIT` pinned in `variables.env`, when declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_commit: Option<String>,
}

/// Optimization pipeline status (PGO, BOLT, and hot-path codegen verification) for a build.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BuildOptimizations {
    /// Whether Profile-Guided Optimization was applied to the final binary.
    pub pgo_applied: bool,
    /// Whether LLVM BOLT layout optimization was applied to the final binary.
    pub bolt_applied: bool,
    /// Promotion proof outcome (`proven`, `fallback_pgo_only`, `fallback_plain`, etc.).
    pub bolt_proof: String,
    /// SHA-256 digest of the BOLT profile data, when BOLT ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bolt_profile_sha256: Option<String>,
    /// Version string reported by `llvm-bolt`, when used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bolt_version: Option<String>,
    /// Result of the static hot-path disassembly gate (`dsp-hotpath-filter.py`).
    pub codegen_status: String,
}

/// Summary metrics from the PGO workload execution embedded in [`BuildReceipt`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PgoWorkloadInfo {
    /// PGO workload validation status string.
    pub status: String,
    /// Excitation signal gain recorded in the workload receipt, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excitation_gain: Option<f64>,
    /// Total matrix scenarios exercised during PGO profiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_scenarios: Option<u64>,
    /// Total callbacks processed during PGO profiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_callbacks: Option<u64>,
}

/// Output binary and distribution package paths paired with SHA-256 digests.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BuildArtifacts {
    /// Path to the canonical built executable (`target/dist/nam-audio-pipe`).
    pub artifact_path: String,
    /// SHA-256 digest of `artifact_path`.
    pub artifact_sha256: String,
    /// Optional path to the generated `.tar.zst` archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tarball_path: Option<String>,
    /// SHA-256 digest of `tarball_path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tarball_sha256: Option<String>,
    /// Optional path to the generated `.flatpak` bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flatpak_path: Option<String>,
    /// SHA-256 digest of `flatpak_path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flatpak_sha256: Option<String>,
    /// Optional destination path where the binary was installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_path: Option<String>,
    /// SHA-256 digest of `installed_path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_sha256: Option<String>,
}

fn digest_to_hex(digest: impl AsRef<[u8]>) -> String {
    use std::fmt::Write;
    let bytes = digest.as_ref();
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Compute the hex SHA-256 digest of a file.
pub fn hash_file<P: AsRef<Path>>(path: P) -> Result<String, std::io::Error> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let bytes_read = file.read(&mut buffer)?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
    }
    Ok(digest_to_hex(hasher.finalize()))
}

/// Reason an A/B optimization ceremony receipt failed validation for BOLT promotion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CeremonyProofRejection {
    /// Ceremony receipt file does not exist.
    MissingReceipt,
    /// Ceremony receipt could not be parsed as valid JSON.
    InvalidJson(String),
    /// Ceremony receipt schema version does not match the supported version.
    SchemaMismatch,
    /// Ceremony receipt evaluated a different tool/benchmark binary.
    ToolMismatch,
    /// Ceremony receipt was recorded for a different git commit.
    CeremonyStaleCommit {
        /// Expected commit SHA of the current build.
        expected: String,
        /// Commit SHA recorded in the ceremony receipt.
        actual: String,
    },
    /// Ceremony receipt was produced from a dirty working tree.
    CeremonyDirtyTree,
    /// Ceremony receipt `Cargo.lock` digest does not match the current lockfile.
    CeremonyLockMismatch {
        /// Expected `Cargo.lock` SHA-256 digest.
        expected: String,
        /// `Cargo.lock` SHA-256 digest recorded in the ceremony receipt.
        actual: String,
    },
    /// Ceremony verdict did not authorize an optimized tier.
    VerdictNotOptimized(String),
    /// BOLT execution or validation failed during the ceremony.
    CeremonyBoltFailed(String),
}

impl CeremonyProofRejection {
    /// Returns the machine-readable rejection reason code.
    pub fn reason_code(&self) -> &'static str {
        match self {
            Self::MissingReceipt => "ceremony_missing_receipt",
            Self::InvalidJson(_) => "ceremony_invalid_json",
            Self::SchemaMismatch => "ceremony_schema_mismatch",
            Self::ToolMismatch => "ceremony_tool_mismatch",
            Self::CeremonyStaleCommit { .. } => "ceremony_stale_commit",
            Self::CeremonyDirtyTree => "ceremony_dirty_tree",
            Self::CeremonyLockMismatch { .. } => "ceremony_lock_mismatch",
            Self::VerdictNotOptimized(_) => "verdict_not_optimized",
            Self::CeremonyBoltFailed(_) => "ceremony_bolt_failed",
        }
    }
}

impl std::fmt::Display for CeremonyProofRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingReceipt => write!(f, "ceremony_missing_receipt"),
            Self::InvalidJson(msg) => write!(f, "ceremony_invalid_json: {msg}"),
            Self::SchemaMismatch => write!(f, "ceremony_schema_mismatch"),
            Self::ToolMismatch => write!(f, "ceremony_tool_mismatch"),
            Self::CeremonyStaleCommit { expected, actual } => {
                write!(
                    f,
                    "ceremony_stale_commit: expected {expected}, got {actual}"
                )
            }
            Self::CeremonyDirtyTree => write!(f, "ceremony_dirty_tree"),
            Self::CeremonyLockMismatch { expected, actual } => {
                write!(
                    f,
                    "ceremony_lock_mismatch: expected {expected}, got {actual}"
                )
            }
            Self::VerdictNotOptimized(v) => write!(f, "ceremony_verdict_not_optimized: {v}"),
            Self::CeremonyBoltFailed(cause) => write!(f, "ceremony_bolt_failed: {cause}"),
        }
    }
}

/// Validates the A/B optimization ceremony receipt against the expected repository and lockfile hashes.
pub fn validate_ab_opt_ceremony_receipt<P: AsRef<Path>>(
    path: P,
    expected_git_sha: Option<&str>,
    expected_lock_sha: Option<&str>,
) -> Result<(String, Option<String>, Option<String>, String), CeremonyProofRejection> {
    let p = path.as_ref();
    if !p.exists() {
        return Err(CeremonyProofRejection::MissingReceipt);
    }
    let content =
        fs::read_to_string(p).map_err(|e| CeremonyProofRejection::InvalidJson(e.to_string()))?;
    let doc: serde_json::Value = serde_json::from_str(&content)
        .map_err(|e| CeremonyProofRejection::InvalidJson(e.to_string()))?;

    if doc.get("schema_version").and_then(|v| v.as_u64()) != Some(2) {
        return Err(CeremonyProofRejection::SchemaMismatch);
    }
    if doc.get("tool").and_then(|v| v.as_str()) != Some("ab-opt-ceremony") {
        return Err(CeremonyProofRejection::ToolMismatch);
    }

    let prov = doc
        .get("provenance")
        .ok_or_else(|| CeremonyProofRejection::InvalidJson("missing provenance object".into()))?;
    match prov.get("git_dirty").and_then(|v| v.as_bool()) {
        Some(false) => {}
        Some(true) => return Err(CeremonyProofRejection::CeremonyDirtyTree),
        None => {
            return Err(CeremonyProofRejection::InvalidJson(
                "provenance.git_dirty must be explicitly false".into(),
            ));
        }
    }
    if let Some(expected_sha) = expected_git_sha {
        let actual = prov.get("git_sha").and_then(|v| v.as_str()).unwrap_or("");
        if actual != expected_sha {
            return Err(CeremonyProofRejection::CeremonyStaleCommit {
                expected: expected_sha.to_string(),
                actual: actual.to_string(),
            });
        }
    }
    if let Some(expected_lock) = expected_lock_sha {
        let actual = prov
            .get("cargo_lock_sha256")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if actual != expected_lock {
            return Err(CeremonyProofRejection::CeremonyLockMismatch {
                expected: expected_lock.to_string(),
                actual: actual.to_string(),
            });
        }
    }

    let verdict = doc
        .get("verdict")
        .and_then(|v| v.as_str())
        .unwrap_or("UNOPTIMIZED");
    if verdict != "PGO+BOLT" && verdict != "PGO-ONLY" && verdict != "UNOPTIMIZED" {
        return Err(CeremonyProofRejection::VerdictNotOptimized(
            verdict.to_string(),
        ));
    }
    if verdict == "PGO-ONLY" && doc.get("bolt_applied").and_then(|v| v.as_bool()) != Some(true) {
        let cause = doc
            .get("bolt_cause")
            .and_then(|v| v.as_str())
            .unwrap_or("BOLT not applied");
        let is_skipped = cause.starts_with("BOLT_SKIPPED:")
            || cause == "BOLT not applied"
            || doc.get("verdict_reason").and_then(|v| v.as_str()) == Some("bolt_not_applied");
        if !is_skipped {
            return Err(CeremonyProofRejection::CeremonyBoltFailed(
                cause.to_string(),
            ));
        }
    }

    let lbr = doc.get("bolt_lbr");
    let samples = lbr.and_then(|l| l.get("samples")).and_then(|s| {
        s.as_str()
            .map(|v| v.to_string())
            .or_else(|| s.as_u64().map(|u| u.to_string()))
    });
    let fdata_sha = lbr
        .and_then(|l| l.get("fdata_sha256"))
        .and_then(|s| s.as_str())
        .map(|s| s.to_string());

    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let hex = digest_to_hex(hasher.finalize());
    let proof_id = format!("ab-opt-ceremony:{}", &hex[..16.min(hex.len())]);

    Ok((proof_id, samples, fdata_sha, verdict.to_string()))
}

/// Parse `ab-opt-ceremony-receipt.json` into `(proof_id, samples, fdata_sha)`.
pub fn parse_ab_opt_ceremony_receipt<P: AsRef<Path>>(
    path: P,
) -> Option<(String, Option<String>, Option<String>)> {
    validate_ab_opt_ceremony_receipt(path, None, None)
        .ok()
        .map(|(proof_id, samples, fdata_sha, _)| (proof_id, samples, fdata_sha))
}

/// Parse the PGO workload receipt summary.
pub fn parse_pgo_workload_receipt<P: AsRef<Path>>(path: P) -> Option<PgoWorkloadInfo> {
    let content = fs::read_to_string(path).ok()?;
    let doc: serde_json::Value = serde_json::from_str(&content).ok()?;
    let no_stage_skipped = doc
        .get("no_stage_skipped")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let status = if no_stage_skipped { "PASSED" } else { "FAILED" }.to_string();
    let cells = doc.get("cells").and_then(|v| v.as_array());
    let total_scenarios = cells.map(|c| c.len() as u64);
    let total_callbacks = cells.map(|c| {
        c.iter()
            .filter_map(|cell| cell.get("blocks").and_then(|v| v.as_u64()))
            .sum()
    });
    Some(PgoWorkloadInfo {
        status,
        excitation_gain: doc.get("excitation_gain").and_then(|g| g.as_f64()),
        total_scenarios,
        total_callbacks,
    })
}

const MIN_TOTAL_BLOCKS: u64 = 1000;
const MIN_CELL_BLOCKS: u64 = 4;
const TOPOLOGIES: [&str; 3] = ["wavenet_a1", "wavenet_a2", "lstm"];
const OPTIONAL_TOPOLOGIES: [&str; 1] = ["other"];
const DSP_GROUPS: [&str; 6] = [
    "resampler",
    "inference",
    "oversample",
    "cabsim",
    "bridge",
    "recording",
];
const MATRIX_DIMENSIONS: [(&str, &[&str]); 6] = [
    ("rates", &["44100", "48000", "96000"]),
    ("quantums", &["32", "64", "128", "256", "512", "1024"]),
    ("oversampling", &["Off", "2x", "4x"]),
    ("cabsim", &["ir", "bypass"]),
    ("recording", &["no", "yes"]),
    ("gate", &["on", "off"]),
];

fn get_u64(doc: &serde_json::Value, path: &[&str]) -> u64 {
    let mut node = doc;
    for key in path {
        node = match node.get(*key) {
            Some(v) => v,
            None => return 0,
        };
    }
    node.as_u64().unwrap_or(0)
}

fn cell_u64(cell: &serde_json::Value, key: &str, idx: usize) -> Result<u64, String> {
    cell.get(key)
        .and_then(|v| v.as_u64())
        .ok_or_else(|| format!("PGO cell[{idx}] is missing valid integer field '{key}'"))
}

fn cell_str<'a>(cell: &'a serde_json::Value, key: &str, idx: usize) -> Result<&'a str, String> {
    cell.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("PGO cell[{idx}] is missing valid string field '{key}'"))
}

fn check_known_topology_keys(
    doc: &serde_json::Value,
    path: &[&str],
    label: &str,
    present_optional: &[&str],
) -> Result<(), String> {
    let mut node = doc;
    for key in path {
        node = match node.get(*key) {
            Some(v) => v,
            None => return Ok(()),
        };
    }
    let obj = node
        .as_object()
        .ok_or_else(|| format!("PGO {label} must be a JSON object"))?;
    for key in obj.keys() {
        if TOPOLOGIES.contains(&key.as_str()) {
            continue;
        }
        if OPTIONAL_TOPOLOGIES.contains(&key.as_str()) {
            if !present_optional.contains(&key.as_str()) {
                return Err(format!(
                    "PGO {label} declares topology '{key}' with no matching cells"
                ));
            }
            continue;
        }
        return Err(format!("PGO {label} declares unknown topology '{key}'"));
    }
    Ok(())
}

fn reconcile_pgo_cells(doc: &serde_json::Value) -> Result<(), String> {
    use std::collections::BTreeMap;

    let cells = doc
        .get("cells")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "PGO receipt is missing 'cells' array".to_string())?;
    if cells.is_empty() {
        return Err("PGO receipt 'cells' array is empty".to_string());
    }

    let mut topo_blocks: BTreeMap<&str, u64> = TOPOLOGIES
        .iter()
        .chain(OPTIONAL_TOPOLOGIES.iter())
        .map(|&t| (t, 0))
        .collect();
    let mut min_blocks: BTreeMap<&str, u64> = TOPOLOGIES
        .iter()
        .chain(OPTIONAL_TOPOLOGIES.iter())
        .map(|&t| (t, u64::MAX))
        .collect();
    let mut min_frames: BTreeMap<&str, u64> = TOPOLOGIES
        .iter()
        .chain(OPTIONAL_TOPOLOGIES.iter())
        .map(|&t| (t, u64::MAX))
        .collect();
    let mut group_min_frames: BTreeMap<(&str, &str), u64> = BTreeMap::new();
    let mut cov: BTreeMap<&str, BTreeMap<String, u64>> = MATRIX_DIMENSIONS
        .iter()
        .map(|&(dim, vals)| {
            (
                dim,
                vals.iter()
                    .map(|&v| (v.to_string(), 0u64))
                    .collect::<BTreeMap<_, _>>(),
            )
        })
        .collect();

    for (idx, cell) in cells.iter().enumerate() {
        let topology = cell_str(cell, "topology", idx)?;
        let Some(&canonical_topo) = TOPOLOGIES
            .iter()
            .chain(OPTIONAL_TOPOLOGIES.iter())
            .find(|&&t| t == topology)
        else {
            return Err(format!(
                "PGO cell[{idx}] declares unknown topology '{topology}'"
            ));
        };
        let blocks = cell_u64(cell, "blocks", idx)?;
        if blocks < MIN_CELL_BLOCKS {
            return Err(format!(
                "PGO cell[{idx}] topology '{canonical_topo}' blocks={blocks} (required >= {MIN_CELL_BLOCKS})"
            ));
        }
        let frames = cell_u64(cell, "frames", idx)?;
        if frames == 0 {
            return Err(format!("PGO cell[{idx}] advanced 0 frames"));
        }

        let rate = cell_u64(cell, "rate_hz", idx)?.to_string();
        let quantum = cell_u64(cell, "quantum_frames", idx)?.to_string();
        let os = cell_str(cell, "oversampling", idx)?;
        let cabsim = cell_str(cell, "cabsim", idx)?;
        let recording = cell_str(cell, "recording", idx)?;
        let gate = cell_str(cell, "gate", idx)?;

        for (dim, val) in [
            ("rates", rate.as_str()),
            ("quantums", quantum.as_str()),
            ("oversampling", os),
            ("cabsim", cabsim),
            ("recording", recording),
            ("gate", gate),
        ] {
            let bucket = cov
                .get_mut(dim)
                .and_then(|m| m.get_mut(val))
                .ok_or_else(|| {
                    format!("PGO cell[{idx}] has unknown value '{val}' for dimension '{dim}'")
                })?;
            *bucket = bucket
                .checked_add(blocks)
                .ok_or_else(|| format!("PGO coverage overflow on '{dim}={val}'"))?;
        }

        let topo_total = topo_blocks
            .get_mut(canonical_topo)
            .expect("topology bucket");
        *topo_total = topo_total
            .checked_add(blocks)
            .ok_or_else(|| format!("PGO topology_blocks overflow on '{canonical_topo}'"))?;

        let mb = min_blocks.get_mut(canonical_topo).expect("min_blocks");
        *mb = (*mb).min(blocks);
        let mf = min_frames.get_mut(canonical_topo).expect("min_frames");
        *mf = (*mf).min(frames);

        for (group, field, only_positive) in [
            ("resampler", "resampler_frames", false),
            ("inference", "inference_frames", false),
            ("bridge", "bridge_frames", false),
            ("oversample", "oversample_frames", true),
            ("cabsim", "cabsim_frames", true),
            ("recording", "recording_frames", true),
        ] {
            let g_frames = cell_u64(cell, field, idx)?;
            if only_positive && g_frames == 0 {
                continue;
            }
            let slot = group_min_frames.entry((group, canonical_topo)).or_insert(0);
            if *slot == 0 || g_frames < *slot {
                *slot = g_frames;
            }
        }
    }

    let present_optional: Vec<&str> = OPTIONAL_TOPOLOGIES
        .iter()
        .copied()
        .filter(|&t| min_blocks[t] != u64::MAX)
        .collect();

    check_known_topology_keys(
        doc,
        &["topology_blocks"],
        "topology_blocks",
        &present_optional,
    )?;
    check_known_topology_keys(
        doc,
        &["coverage", "topologies"],
        "coverage.topologies",
        &present_optional,
    )?;
    check_known_topology_keys(
        doc,
        &["progress", "min_blocks_per_topology"],
        "progress.min_blocks_per_topology",
        &present_optional,
    )?;
    check_known_topology_keys(
        doc,
        &["progress", "min_frames_per_topology"],
        "progress.min_frames_per_topology",
        &present_optional,
    )?;
    for group in DSP_GROUPS {
        check_known_topology_keys(
            doc,
            &["progress", "groups", group, "min_frames_per_topology"],
            &format!("progress.groups.{group}.min_frames_per_topology"),
            &present_optional,
        )?;
    }

    for topology in TOPOLOGIES.iter().chain(present_optional.iter()) {
        let actual_total = topo_blocks[topology];
        let declared_total = get_u64(doc, &["topology_blocks", topology]);
        if declared_total != actual_total {
            return Err(format!(
                "PGO topology_blocks['{topology}'] mismatch: declared {declared_total}, cells sum {actual_total}"
            ));
        }
        if doc
            .get("coverage")
            .and_then(|c| c.get("topologies"))
            .is_some()
        {
            let declared_cov = get_u64(doc, &["coverage", "topologies", topology]);
            if declared_cov != actual_total {
                return Err(format!(
                    "PGO coverage.topologies['{topology}'] mismatch: declared {declared_cov}, cells sum {actual_total}"
                ));
            }
        }
        let actual_min_blocks = min_blocks[topology];
        if actual_min_blocks == u64::MAX {
            return Err(format!(
                "PGO receipt has no cells for topology '{topology}'"
            ));
        }
        if actual_min_blocks < MIN_CELL_BLOCKS {
            return Err(format!(
                "topology '{topology}' min cell blocks = {actual_min_blocks} (required >= {MIN_CELL_BLOCKS})"
            ));
        }
        let declared_min_blocks = get_u64(doc, &["progress", "min_blocks_per_topology", topology]);
        if declared_min_blocks != actual_min_blocks {
            return Err(format!(
                "PGO min_blocks_per_topology['{topology}'] mismatch: declared {declared_min_blocks}, cells min {actual_min_blocks}"
            ));
        }
        let actual_min_frames = min_frames[topology];
        if actual_min_frames == 0 {
            return Err(format!("topology '{topology}' advanced 0 frames"));
        }
        let declared_min_frames = get_u64(doc, &["progress", "min_frames_per_topology", topology]);
        if declared_min_frames != actual_min_frames {
            return Err(format!(
                "PGO min_frames_per_topology['{topology}'] mismatch: declared {declared_min_frames}, cells min {actual_min_frames}"
            ));
        }
        for group in DSP_GROUPS {
            let actual_group = group_min_frames
                .get(&(group, *topology))
                .copied()
                .unwrap_or(0);
            if actual_group == 0 {
                return Err(format!(
                    "DSP group '{group}' advanced 0 frames for topology '{topology}'"
                ));
            }
            let declared_group = get_u64(
                doc,
                &[
                    "progress",
                    "groups",
                    group,
                    "min_frames_per_topology",
                    topology,
                ],
            );
            if declared_group != actual_group {
                return Err(format!(
                    "PGO group '{group}' min_frames for '{topology}' mismatch: declared {declared_group}, cells min {actual_group}"
                ));
            }
        }
    }

    for (dim, required) in MATRIX_DIMENSIONS {
        for val in required {
            let actual = cov[dim][*val];
            let declared = get_u64(doc, &["coverage", dim, val]);
            if declared != actual {
                return Err(format!(
                    "PGO coverage['{dim}']['{val}'] mismatch: declared {declared}, cells sum {actual}"
                ));
            }
        }
    }
    Ok(())
}

/// Fail-closed validation of the PGO coverage matrix receipt.
///
/// Mirrors the worked contract of `pgo_workload`: every topology must advance
/// at least `MIN_TOTAL_BLOCKS` and `MIN_CELL_BLOCKS` per matrix cell, every
/// DSP group must advance frames, every matrix dimension value must be
/// exercised, no mandatory stage may be skipped, and individual `cells` must
/// reconcile against every declared aggregate without rejecting legitimate
/// duplicate dimension tuples from distinct models.
pub fn validate_pgo_matrix<P: AsRef<Path>>(path: P) -> Result<String, String> {
    let path = path.as_ref();
    let content = fs::read_to_string(path)
        .map_err(|e| format!("cannot read PGO receipt {}: {e}", path.display()))?;
    let doc: serde_json::Value = serde_json::from_str(&content)
        .map_err(|e| format!("cannot parse PGO receipt {}: {e}", path.display()))?;
    if doc.get("schema_version").and_then(|v| v.as_u64()) != Some(2) {
        return Err("PGO receipt schema_version must be 2 (matrix)".to_string());
    }
    for topology in TOPOLOGIES {
        let total = get_u64(&doc, &["topology_blocks", topology]);
        if total < MIN_TOTAL_BLOCKS {
            return Err(format!(
                "topology '{topology}' total blocks = {total} (required >= {MIN_TOTAL_BLOCKS})"
            ));
        }
        let min_cell = get_u64(&doc, &["progress", "min_blocks_per_topology", topology]);
        if min_cell < MIN_CELL_BLOCKS {
            return Err(format!(
                "topology '{topology}' min cell blocks = {min_cell} (required >= {MIN_CELL_BLOCKS})"
            ));
        }
        let frames = get_u64(&doc, &["progress", "min_frames_per_topology", topology]);
        if frames == 0 {
            return Err(format!("topology '{topology}' advanced 0 frames"));
        }
        for group in DSP_GROUPS {
            let group_frames = get_u64(
                &doc,
                &[
                    "progress",
                    "groups",
                    group,
                    "min_frames_per_topology",
                    topology,
                ],
            );
            if group_frames == 0 {
                return Err(format!(
                    "DSP group '{group}' advanced 0 frames for topology '{topology}'"
                ));
            }
        }
    }
    for (dimension, required) in MATRIX_DIMENSIONS {
        for value in required {
            if get_u64(&doc, &["coverage", dimension, value]) == 0 {
                return Err(format!(
                    "matrix dimension '{dimension}' value '{value}' was not exercised"
                ));
            }
        }
    }
    if doc.get("no_stage_skipped").and_then(|v| v.as_bool()) != Some(true) {
        return Err("no_stage_skipped is not true; a mandatory DSP stage was skipped".to_string());
    }
    reconcile_pgo_cells(&doc)?;
    Ok(format!(
        "PGO matrix valid: topologies={} cells_min={MIN_CELL_BLOCKS} blocks_min={MIN_TOTAL_BLOCKS}",
        TOPOLOGIES.join(",")
    ))
}

/// Extract the `NeuralAmpModeler-rs` provenance from `Cargo.lock`.
///
/// The lockfile is the single source of truth: a crates.io dependency declares
/// `source = "registry+..."` plus a checksum; a path dependency has neither.
pub fn extract_engine_provenance(cargo_lock_path: &Path) -> EngineProvenance {
    let Ok(content) = fs::read_to_string(cargo_lock_path) else {
        return EngineProvenance {
            dependency_type: "missing_lockfile".to_string(),
            version: "unknown".to_string(),
            checksum: None,
            resolved_commit: None,
            resolved_dirty: None,
            pinned_commit: None,
        };
    };
    let mut in_pkg = false;
    let mut version = "unknown".to_string();
    let mut checksum = None;
    let mut dep_type = "workspace_or_path".to_string();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            in_pkg = false;
        } else if trimmed == "name = \"NeuralAmpModeler-rs\"" {
            in_pkg = true;
        } else if in_pkg {
            if let Some(v) = trimmed.strip_prefix("version = \"") {
                version = v.trim_end_matches('"').to_string();
            } else if let Some(s) = trimmed.strip_prefix("source = \"") {
                let src = s.trim_end_matches('"');
                if src.starts_with("registry+") {
                    dep_type = "crates.io".to_string();
                } else if src.starts_with("git+") {
                    dep_type = "git".to_string();
                } else {
                    dep_type = src.to_string();
                }
            } else if let Some(c) = trimmed.strip_prefix("checksum = \"") {
                checksum = Some(c.trim_end_matches('"').to_string());
            } else if trimmed.starts_with("[[") {
                break;
            }
        }
    }
    EngineProvenance {
        dependency_type: dep_type,
        version,
        checksum,
        resolved_commit: None,
        resolved_dirty: None,
        pinned_commit: None,
    }
}

/// Identity of the engine source actually consumed by a path dependency.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EngineSourceIdentity {
    /// Resolved git commit SHA of the sibling engine checkout, if detected.
    pub resolved_commit: Option<String>,
    /// Whether the sibling engine checkout has uncommitted changes.
    pub resolved_dirty: Option<bool>,
    /// Expected `ENGINE_COMMIT` pinned in `variables.env`, if declared.
    pub pinned_commit: Option<String>,
}

/// Path declared for `NeuralAmpModeler-rs` under `[patch.crates-io]`, if any.
pub fn engine_patch_path(cargo_toml: &str) -> Option<String> {
    let mut in_patch = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_patch = trimmed == "[patch.crates-io]";
            continue;
        }
        if in_patch && trimmed.starts_with("NeuralAmpModeler-rs") {
            let rest = trimmed.split_once("path")?.1;
            let start = rest.find('"')? + 1;
            let end = start + rest[start..].find('"')?;
            return Some(rest[start..end].to_string());
        }
    }
    None
}

/// `ENGINE_COMMIT` declared in a `variables.env` file.
pub fn pinned_engine_commit(variables_env: &str) -> Option<String> {
    variables_env.lines().find_map(|line| {
        let value = line.trim().strip_prefix("ENGINE_COMMIT=")?;
        Some(value.trim().trim_matches('"').to_string())
    })
}

fn git_in_repo_root(dir: &Path, args: &[&str]) -> Option<String> {
    let canonical = fs::canonicalize(dir).ok()?;
    let top = git_stdout(&canonical, &["rev-parse", "--show-toplevel"])?;
    if fs::canonicalize(top).ok()? != canonical {
        return None;
    }
    git_stdout(&canonical, args)
}

fn git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Resolve the engine source actually used by the project's `[patch.crates-io]`
/// path, comparing its HEAD and worktree state with `variables.env` `ENGINE_COMMIT`.
/// Only the path declared by the project is followed; no sibling layout is assumed.
pub fn resolve_engine_identity(project_root: &Path) -> EngineSourceIdentity {
    let pinned_commit = fs::read_to_string(project_root.join("variables.env"))
        .ok()
        .and_then(|s| pinned_engine_commit(&s));
    let Some(patch) = fs::read_to_string(project_root.join("Cargo.toml"))
        .ok()
        .and_then(|s| engine_patch_path(&s))
    else {
        return EngineSourceIdentity {
            pinned_commit,
            ..EngineSourceIdentity::default()
        };
    };
    let engine_dir = project_root.join(patch);
    let resolved_commit = git_in_repo_root(&engine_dir, &["rev-parse", "HEAD"]);
    let resolved_dirty =
        git_in_repo_root(&engine_dir, &["status", "--porcelain"]).map(|status| !status.is_empty());
    EngineSourceIdentity {
        resolved_commit,
        resolved_dirty,
        pinned_commit,
    }
}

impl EngineProvenance {
    /// Attaches resolved local/git repository identity metadata when not sourced from `crates.io`.
    pub fn with_identity(mut self, identity: EngineSourceIdentity) -> Self {
        if self.dependency_type != "crates.io" {
            self.resolved_commit = identity.resolved_commit;
            self.resolved_dirty = identity.resolved_dirty;
            self.pinned_commit = identity.pinned_commit;
        }
        self
    }

    /// Crates.io sources are pinned by the lockfile checksum. Path or git sources
    /// are pinned only when the resolved HEAD equals `ENGINE_COMMIT` and the tree is clean.
    pub fn is_pinned(&self) -> bool {
        if self.dependency_type == "crates.io" {
            return true;
        }
        match (
            &self.resolved_commit,
            &self.pinned_commit,
            self.resolved_dirty,
        ) {
            (Some(resolved), Some(pinned), Some(false)) => resolved == pinned,
            _ => false,
        }
    }
}
