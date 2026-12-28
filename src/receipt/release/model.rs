// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) 2026 Fábio Henrique de Lima Silva (fhl.bsb@gmail.com) All rights reserved.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::receipt::build::{
    BuildOptimizations, BuildProvenance, EngineProvenance, PackageInfo, PgoWorkloadInfo, hash_file,
};

pub(super) const ARTIFACT_SHA256_KEY: &str = "artifact_sha256";
pub(super) const ARTIFACT_PATH_KEY: &str = "artifact_path";
pub(super) const ARTIFACT_EXERCISED_KEY: &str = "artifact_exercised";

/// Authoritative release certification receipt (`target/dist/release-receipt.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseReceipt {
    /// Receipt schema version identifier.
    pub schema_version: String,
    /// UTC ISO-8601 timestamp when certification ran.
    pub timestamp_utc: String,
    /// Certification status (e.g. `CERTIFIED` or `REJECTED`).
    pub status: String,
    /// Whether certification ran under `--strict` fail-closed mode.
    pub strict_mode: bool,
    /// Blocking failure identifiers recorded during certification.
    #[serde(default)]
    pub fails: Vec<String>,
    /// Typed gap identifiers propagated from build or long audit.
    #[serde(default)]
    pub gaps: Vec<String>,
    /// Human-readable explanations for any rejection or fallback.
    #[serde(default)]
    pub reasons: Vec<String>,
    /// Package name and version reconciled across receipts.
    pub package: PackageInfo,
    /// Build provenance carried forward from `build-receipt.json`.
    pub provenance: BuildProvenance,
    /// Engine dependency provenance carried forward from `build-receipt.json`.
    pub engine_provenance: EngineProvenance,
    /// Optimization pipeline summary carried forward from `build-receipt.json`.
    pub optimizations: BuildOptimizations,
    /// Optional PGO workload summary carried forward from `build-receipt.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pgo_workload: Option<PgoWorkloadInfo>,
    /// Reconciled release binary and package artifacts with SHA-256 digests.
    pub artifacts: ReleaseArtifacts,
    /// Reconciled long-audit receipt summary.
    pub long_audit: ReleaseLongAudit,
    /// Final optimization tier verdict (e.g. `PGO+BOLT`, `PGO-ONLY`, `PLAIN-ONLY`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
}

/// Reconciled release artifact paths, SHA-256 digests, and cross-receipt consistency state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseArtifacts {
    /// Path to the certified binary (`target/dist/nam-audio-pipe`).
    pub artifact_path: String,
    /// Verified SHA-256 digest of `artifact_path`.
    pub artifact_sha256: String,
    /// Cross-receipt consistency label (`match`, `mismatch`, `absent`, or `incomplete`).
    pub artifact_consistency: String,
    /// Optional path to the packaged `.tar.zst` archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tarball_path: Option<String>,
    /// SHA-256 digest of `tarball_path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tarball_sha256: Option<String>,
    /// Optional path to the packaged `.flatpak` bundle.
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

/// Summary of the long-audit run included inside a release receipt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseLongAudit {
    /// Path to the reconciled long-audit receipt file.
    pub receipt_path: String,
    /// Aggregated status reported by the long-audit receipt.
    pub status: String,
    /// Total tests executed across the long-audit run.
    pub tests_executed: u64,
    /// Total wall-clock duration of the long-audit run in milliseconds.
    pub duration_ms: u64,
    /// Per-phase summaries reconciled from the long-audit receipt.
    #[serde(default)]
    pub phases: Vec<ReleaseLongPhaseSummary>,
    /// Mode evidence from the human-readable receipt: `STRICT: 1`,
    /// `NAM_RT_STRICT: 1` and `MODE: full` must be present for certification.
    #[serde(default)]
    pub strict_evidence: String,
}

/// Per-phase summary embedded in [`ReleaseLongAudit`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseLongPhaseSummary {
    /// Canonical phase identifier (e.g. `phase0`..`phase10`).
    pub phase_id: String,
    /// Phase verdict string from the long-audit receipt.
    pub status: String,
    /// Test count reported for this phase.
    pub tests_executed: u64,
    /// Typed gaps declared by this phase.
    #[serde(default)]
    pub gaps: Vec<String>,
    /// Artifact SHA-256 digest bound to this phase, when declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_sha256: Option<String>,
    /// Whether this phase directly executed the packaged artifact binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_exercised: Option<bool>,
}

/// Cross-check status between the built artifact SHA-256 and the audited phase receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactConsistency {
    /// All audited artifact-exercising phases agree on the same SHA-256 digest.
    Match {
        /// Shared SHA-256 digest declared across all matching phases.
        declared: String,
    },
    /// Phases report conflicting SHA-256 digests.
    Mismatch {
        /// Explanation detailing the conflicting digests.
        reason: String,
    },
    /// No artifact-exercising phase declared a digest.
    Absent {
        /// Explanation noting the missing digest declarations.
        reason: String,
    },
    /// Only a subset of artifact-exercising phases declared a digest.
    Incomplete {
        /// Explanation naming the phases missing digests.
        reason: String,
    },
}

impl ArtifactConsistency {
    /// Returns the canonical serialized label (`match`, `mismatch`, `absent`, or `incomplete`).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Match { .. } => "match",
            Self::Mismatch { .. } => "mismatch",
            Self::Absent { .. } => "absent",
            Self::Incomplete { .. } => "incomplete",
        }
    }

    /// Returns a descriptive failure reason when consistency is not [`ArtifactConsistency::Match`].
    pub fn problem(&self) -> Option<String> {
        match self {
            Self::Match { .. } => None,
            Self::Mismatch { reason } | Self::Absent { reason } | Self::Incomplete { reason } => {
                Some(reason.clone())
            }
        }
    }

    /// SHA declared by the receipt, when the lines agree on one value.
    pub fn declared_sha256(&self) -> Option<&str> {
        match self {
            Self::Match { declared } => Some(declared.as_str()),
            _ => None,
        }
    }

    /// Exit code contract of `pipe_long_receipt verify-artifact`.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Match { .. } => 0,
            Self::Mismatch { .. } => 1,
            Self::Absent { .. } => 3,
            Self::Incomplete { .. } => 4,
        }
    }
}

/// Verify that every long-audit line declares the same artifact.
pub fn verify_receipt_artifact(receipt_path: &Path, artifact_path: &Path) -> ArtifactConsistency {
    let content = match fs::read_to_string(receipt_path) {
        Ok(c) => c,
        Err(e) => {
            return ArtifactConsistency::Absent {
                reason: format!("cannot read {}: {e}", receipt_path.display()),
            };
        }
    };
    let mut shas = BTreeSet::new();
    let mut paths = BTreeSet::new();
    let mut declared_count = 0usize;
    let mut total = 0usize;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        total += 1;
        let value: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                return ArtifactConsistency::Mismatch {
                    reason: format!("invalid JSON line in {}: {e}", receipt_path.display()),
                };
            }
        };
        if let Some(sha) = value
            .get(ARTIFACT_SHA256_KEY)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            declared_count += 1;
            shas.insert(sha.to_string());
        }
        if let Some(path) = value
            .get(ARTIFACT_PATH_KEY)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            paths.insert(path.to_string());
        }
    }
    if total == 0 || declared_count == 0 {
        return ArtifactConsistency::Absent {
            reason: "long audit declares no artifact SHA".to_string(),
        };
    }
    if declared_count != total {
        return ArtifactConsistency::Incomplete {
            reason: format!("only {declared_count}/{total} receipt lines declare an artifact SHA"),
        };
    }
    if shas.len() != 1 || paths.len() > 1 {
        return ArtifactConsistency::Mismatch {
            reason: "long audit declares conflicting artifacts".to_string(),
        };
    }
    let declared = shas.into_iter().next().unwrap_or_default();
    match hash_file(artifact_path) {
        Ok(actual) if actual == declared => ArtifactConsistency::Match { declared },
        Ok(actual) => ArtifactConsistency::Mismatch {
            reason: format!("long audit declares {declared} but artifact is {actual}"),
        },
        Err(e) => ArtifactConsistency::Mismatch {
            reason: format!("cannot hash artifact {}: {e}", artifact_path.display()),
        },
    }
}
