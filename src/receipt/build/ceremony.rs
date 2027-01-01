// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

//! A/B optimization ceremony receipt validation and PGO workload summary parsing.

use super::{PgoWorkloadInfo, digest_to_hex};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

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
    /// Ceremony receipt recorded a different engine commit than the one resolved on disk.
    CeremonyEngineMismatch {
        /// Expected resolved engine commit SHA.
        expected: String,
        /// Engine commit SHA recorded in the ceremony receipt.
        actual: String,
    },
    /// Ceremony receipt was produced against a dirty patched engine checkout.
    CeremonyEngineDirty,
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
            Self::CeremonyEngineMismatch { .. } => "ceremony_engine_mismatch",
            Self::CeremonyEngineDirty => "ceremony_engine_dirty",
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
            Self::CeremonyEngineMismatch { expected, actual } => {
                write!(
                    f,
                    "ceremony_engine_mismatch: expected {expected}, got {actual}"
                )
            }
            Self::CeremonyEngineDirty => write!(f, "ceremony_engine_dirty"),
            Self::VerdictNotOptimized(v) => write!(f, "ceremony_verdict_not_optimized: {v}"),
            Self::CeremonyBoltFailed(cause) => write!(f, "ceremony_bolt_failed: {cause}"),
        }
    }
}

/// Validates the A/B optimization ceremony receipt against the expected repository,
/// lockfile, and optional resolved engine commit hashes.
pub fn validate_ab_opt_ceremony_receipt_with_engine<P: AsRef<Path>>(
    path: P,
    expected_git_sha: Option<&str>,
    expected_lock_sha: Option<&str>,
    expected_engine_commit: Option<&str>,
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

    if prov.get("engine_dirty").and_then(|v| v.as_bool()) == Some(true) {
        return Err(CeremonyProofRejection::CeremonyEngineDirty);
    }
    if let Some(expected_engine) = expected_engine_commit {
        let actual = prov
            .get("engine_commit")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if actual != expected_engine {
            return Err(CeremonyProofRejection::CeremonyEngineMismatch {
                expected: expected_engine.to_string(),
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

/// Validates the A/B optimization ceremony receipt against the expected repository and lockfile hashes.
pub fn validate_ab_opt_ceremony_receipt<P: AsRef<Path>>(
    path: P,
    expected_git_sha: Option<&str>,
    expected_lock_sha: Option<&str>,
) -> Result<(String, Option<String>, Option<String>, String), CeremonyProofRejection> {
    validate_ab_opt_ceremony_receipt_with_engine(path, expected_git_sha, expected_lock_sha, None)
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
